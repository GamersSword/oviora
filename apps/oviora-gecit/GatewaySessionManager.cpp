// SPDX-License-Identifier: GPL-3.0-only
#include "GatewaySessionManager.h"

#include "oviora/Log.h"
#include "oviora/remoteplay/ChiakiBackend.h"
#include "oviora/remoteplay/SessionInbox.h"
#include "oviora/remoteplay/StreamRecovery.h"

#include <QMetaObject>
#include <winsock2.h>
#include <ws2ipdef.h>
#include <windows.h>
#include <iphlpapi.h>

#include <algorithm>
#include <atomic>
#include <chrono>
#include <cmath>
#include <fstream>
#include <format>
#include <thread>
#include <utility>

#pragma comment(lib, "iphlpapi.lib")

namespace oviora::gecit {
namespace {

std::atomic<int> g_mockOwnerExitDelayMs{0};

// Bytes the server's network cards sent so far (hardware interfaces that are up, no loopback or filter layers);
// nullopt when Windows does not tell
std::optional<std::uint64_t> nicOutOctets() {
    PMIB_IF_TABLE2 table = nullptr;
    if (GetIfTable2(&table) != NO_ERROR || !table) return std::nullopt;
    std::uint64_t sum = 0;
    bool any = false;
    for (ULONG i = 0; i < table->NumEntries; ++i) {
        const MIB_IF_ROW2& row = table->Table[i];
        if (row.Type == IF_TYPE_SOFTWARE_LOOPBACK || row.OperStatus != IfOperStatusUp) continue;
        if (!row.InterfaceAndOperStatusFlags.HardwareInterface || row.InterfaceAndOperStatusFlags.FilterInterface) continue;
        sum += row.OutOctets;
        any = true;
    }
    FreeMibTable(table);
    return any ? std::optional<std::uint64_t>(sum) : std::nullopt;
}

std::string mapFailureMessage(const oviora::remoteplay::NativeSnapshot& native,
                              const oviora::remoteplay::SessionInbox::Snapshot& inbox) {
    if (inbox.state == oviora::remoteplay::SessionState::LoginPinRequired) {
        return "PS5 oturum PIN kodu istiyor.";
    }
    if (native.applicationReason == 0x80108b09u) {
        return "PS5 eşleştirmeyi kabul etmedi.";
    }
    if (native.applicationReason == 0x80108b12u) {
        return "Bu PSN hesabında PS5 Uzaktan Oynatma kapalı.";
    }
    if (native.applicationReason == 0x80108b02u) {
        return "PS5 üzerinde bu PSN hesabı oturumu açık değil.";
    }
    if (native.startupRetryAllowed || native.applicationReason == 0x80108b10u) {
        return "PS5 şu anda başka bir uzaktan oynatma oturumunda.";
    }
    if (native.lastQuitReason == 12 /* CHIAKI_QUIT_REASON_STREAM_CONNECTION_REMOTE_SHUTDOWN */) {
        return "PS5 akışı sonlandırdı.";
    }
    if (native.lastQuitReason == 14 /* CHIAKI_QUIT_REASON_PSN_DATA_CONNECTION_FAILED */) {
        return "PS5 veri bağlantısı açılamadı (NAT/güvenlik duvarı).";
    }
    if (native.lastQuitReason == 15 /* CHIAKI_QUIT_REASON_PSN_CTRL_LOGIN_REJECTED */) {
        return "PS5 kontrol oturumunu reddetti.";
    }
    return "PS5 bağlantısı kurulamadı veya kesildi.";
}

// Contract v3 G: how long the PS5 start waits for the browser's offer to pick the codec.
constexpr auto kCodecDecisionWait = std::chrono::milliseconds(2000);

std::vector<AnnexBTestFrame> loadMockStream(const std::filesystem::path& path, VideoCodec codec) {
    std::ifstream f(path, std::ios::binary);
    if (!f) return {};
    std::vector<std::uint8_t> bytes((std::istreambuf_iterator<char>(f)), std::istreambuf_iterator<char>());
    return splitAnnexBFrames(bytes, codec);
}

bool isHevcPath(const std::filesystem::path& path) {
    std::string ext = path.extension().string();
    for (char& c : ext) c = static_cast<char>((c >= 'A' && c <= 'Z') ? c - 'A' + 'a' : c);
    return ext == ".h265" || ext == ".hevc" || ext == ".265";
}

} // namespace

std::string_view webConnectStage(int connectStage) {
    using oviora::remoteplay::ConnectStage;
    switch (static_cast<ConnectStage>(connectStage)) {
    case ConnectStage::PsnReach: return "psn";
    case ConnectStage::PsnPunch: return "uyandir";
    case ConnectStage::Opening:
    case ConnectStage::PsnData: return "baglanti";
    case ConnectStage::Connected: return "goruntu";
    default: return "";
    }
}

CapacityEstimator::CapacityEstimator(std::uint64_t uplinkKbps, std::size_t maxSessions)
    : uplinkKbps_(std::max<std::uint64_t>(uplinkKbps, 1000)), maxSessions_(maxSessions) {}

std::uint64_t CapacityEstimator::reserveKbps(std::uint32_t sessionKbps) {
    return static_cast<std::uint64_t>(std::ceil(double(sessionKbps) * kReserveFactor));
}

bool CapacityEstimator::sessionCongested(int rttMs, int bestRttMs, double loss) {
    if (loss > 0.10) return true;
    return rttMs > 0 && bestRttMs > 0 && rttMs > std::max(bestRttMs * 2, bestRttMs + 80);
}

void CapacityEstimator::tick(double seconds, std::uint64_t sessionBytes, std::optional<std::uint64_t> nicBytes,
                             std::uint64_t reservedKbps, std::size_t sessions, std::size_t congestedSessions) {
    reservedKbps_ = reservedKbps;
    sessions_ = sessions;
    if (seconds <= 0.05) return;
    window_.push_back({seconds, sessionBytes, nicBytes});
    double total = 0.0;
    for (const auto& w : window_) total += w.seconds;
    while (window_.size() > 1 && total - window_.front().seconds >= kWindowSeconds) {
        total -= window_.front().seconds;
        window_.pop_front();
    }
    const CapacityReport now = report();
    // Full line: many sessions suffer at once (not one player's weak home line), or the card sends near the port speed
    const bool manySuffer = sessions >= 3 && congestedSessions >= 2 && double(congestedSessions) > 0.3 * double(sessions);
    const bool cardFull = now.nicUpKbps > 0 && double(now.nicUpKbps) >= 0.9 * double(uplinkKbps_);
    saturated_ = manySuffer || cardFull;
    if (saturated_) {
        const std::uint64_t out = std::max(now.nicUpKbps, now.measuredUpKbps);
        if (out > 0) {
            const auto clean = static_cast<std::uint64_t>(std::llround(double(out) * 0.9));
            cleanKbps_ = cleanKbps_ ? std::min(*cleanKbps_, clean) : clean;
        }
    } else if (cleanKbps_) {
        const auto grown = static_cast<std::uint64_t>(double(*cleanKbps_) * 1.1) + 1;
        if (grown >= uplinkKbps_) {
            cleanKbps_.reset();
        } else {
            cleanKbps_ = grown;
        }
    }
}

CapacityReport CapacityEstimator::report() const {
    CapacityReport r;
    double seconds = 0.0, nicSeconds = 0.0;
    std::uint64_t bytes = 0, nic = 0;
    for (const auto& w : window_) {
        seconds += w.seconds;
        bytes += w.sessionBytes;
        if (w.nicBytes) {
            nicSeconds += w.seconds;
            nic += *w.nicBytes;
        }
    }
    r.measuredUpKbps = seconds > 0.05 ? static_cast<std::uint64_t>(double(bytes) * 8.0 / 1000.0 / seconds) : 0;
    r.nicUpKbps = nicSeconds > 0.05 ? static_cast<std::uint64_t>(double(nic) * 8.0 / 1000.0 / nicSeconds) : 0;
    const std::uint64_t line = cleanKbps_ ? std::min(uplinkKbps_, *cleanKbps_) : uplinkKbps_;
    r.capKbps = static_cast<std::uint64_t>(std::llround(double(line) * kBudgetShare));
    r.usedKbps = reservedKbps_;
    r.sessions = sessions_;
    r.maxSessions = maxSessions_;
    r.saturated = saturated_;
    return r;
}

struct GatewaySessionManager::ActiveSession {
    std::string wsid;
    std::string shortId;
    std::uint64_t reservedKbps = 0;
    int bestRttMs = -1;
    std::shared_ptr<WebRtcGatewaySession> webrtc;

    std::mutex cacheMutex;
    VideoRelayCache videoCache; // Codec set once the session's codec is decided

    std::mutex inputMutex;
    KumandaSeqTracker seqTracker;
    oviora::remoteplay::ControllerState controller{};
    oviora::remoteplay::HostTime lastInput100ns = 0;

    std::atomic<bool> stopRequested{false};
    std::atomic<bool> idrRequested{false};
    std::atomic<bool> canliSent{false};
    std::atomic<double> lastPs5Loss{0.0};
    std::atomic<bool> endedByGateway{false};
    std::atomic<int> stageRank{0};   // the last connecting step told to PHP (1 psn .. 4 goruntu)

    std::chrono::steady_clock::time_point startedAt = std::chrono::steady_clock::now();
    std::chrono::steady_clock::time_point lastStatsAt = std::chrono::steady_clock::now();
    std::uint64_t lastStatsBytes = 0;
    std::uint64_t lastStatsFrames = 0;

    std::jthread ownerThread;
};

GatewaySessionManager::GatewaySessionManager(const GatewayConfig& config,
                                             PhpGatewayClient& phpClient,
                                             std::filesystem::path mockH264Path,
                                             QObject* parent)
    : QObject(parent),
      config_(config),
      php_(phpClient),
      mockH264Path_(std::move(mockH264Path)),
      statsTimer_(new QTimer(this)),
      capacity_(config.uplinkKbps, config.maxSessions),
      lastNicOctets_(nicOutOctets()) {
    if (!mockH264Path_.empty()) {
        // `--deneme-kaynak x.h264` (or x.h265): the sibling with the other extension, when present, is the
        // other codec's stream, so the mock follows the same codec decision as a PS5 session.
        const bool hevcFirst = isHevcPath(mockH264Path_);
        auto sibling = mockH264Path_;
        sibling.replace_extension(hevcFirst ? ".h264" : ".h265");
        const auto& h264Path = hevcFirst ? sibling : mockH264Path_;
        const auto& h265Path = hevcFirst ? mockH264Path_ : sibling;
        std::error_code ec;
        mockFrames_ = loadMockStream(h264Path, VideoCodec::H264);
        if (std::filesystem::exists(h265Path, ec)) mockFramesH265_ = loadMockStream(h265Path, VideoCodec::H265);
        oviora::log::info("gecit", std::format("deneme-kaynak yuklendi kare={} h265_kare={} yol_ok={}",
                                               mockFrames_.size(), mockFramesH265_.size(),
                                               !mockFrames_.empty() || !mockFramesH265_.empty()));
    }
    statsTimer_->setInterval(5000);
    connect(statsTimer_, &QTimer::timeout, this, &GatewaySessionManager::publishStats);
    statsTimer_->start();
    // PHP admits by this report: the first one right away, then with every stats tick
    QTimer::singleShot(0, this, [this]() {
        if (!shuttingDown_) php_.sendCapacity(capacityReport());
    });
}

GatewaySessionManager::~GatewaySessionManager() {
    if (!shutdownAll()) {
        // A session thread is stuck inside the PS5 library and still points at this object: end the process now
        oviora::log::error("gecit", "oturum is parcaciklari durmadi, surec sonlandiriliyor");
        oviora::Logger::instance().flush();
        TerminateProcess(GetCurrentProcess(), 4);
    }
}

std::size_t GatewaySessionManager::activeCount() const {
    std::lock_guard lock(sessionsMutex_);
    return sessions_.size();
}

std::size_t GatewaySessionManager::pendingStops() const {
    std::lock_guard lock(reapers_->mutex);
    return reapers_->running;
}

CapacityReport GatewaySessionManager::capacityReport() const {
    std::lock_guard lock(capacityMutex_);
    return capacity_.report();
}

void GatewaySessionManager::setMockOwnerExitDelayForTest(std::chrono::milliseconds delay) {
    g_mockOwnerExitDelayMs.store(static_cast<int>(delay.count()));
}

void GatewaySessionManager::handleJobs(std::vector<GwJob> jobs) {
    for (auto& job : jobs) {
        switch (job.type) {
        case GwJob::Type::Start:
            startSession(std::move(job.start));
            break;
        case GwJob::Type::Signal:
            signalSession(job.signal);
            break;
        case GwJob::Type::Stop:
            stopSession(job.stop.wsid, job.stop.reason, true);
            break;
        }
    }
}

void GatewaySessionManager::startSession(GwStartJob job) {
    const std::string shortId = shortWsid(job.wsid);
    if (shuttingDown_) {
        job.wipeToken();
        return;
    }

    {
        std::lock_guard lock(sessionsMutex_);
        if (sessions_.contains(job.wsid)) {
            oviora::log::warn("gecit", std::format("wsid={} already active, ignoring duplicate start", shortId));
            job.wipeToken();
            return;
        }
        if (sessions_.size() >= config_.maxSessions) {
            oviora::log::warn("gecit", std::format("wsid={} rejected: maxSessions={} reached", shortId, config_.maxSessions));
            php_.sendState(job.wsid, "hata", "Geçit kapasitesi dolu.");
            job.wipeToken();
            return;
        }
    }

    const bool mockMode = !mockH264Path_.empty();
    if (!mockMode) {
        if (job.psnDuid.empty() || job.psnToken.empty() ||
            !oviora::remoteplay::accountIdFromBase64(job.psnAccountIdB64)) {
            oviora::log::warn("gecit", std::format("wsid={} invalid PSN parameters", shortId));
            php_.sendState(job.wsid, "hata", "PSN oturum bilgileri geçersiz.");
            job.wipeToken();
            return;
        }
    }

    auto session = std::make_shared<ActiveSession>();
    session->wsid = job.wsid;
    session->shortId = shortId;
    session->reservedKbps = CapacityEstimator::reserveKbps(job.bitrateKbps);

    WebRtcSessionCallbacks cb;
    cb.onLocalSignal = [this, wsid = job.wsid](const std::string& signalJson) {
        QMetaObject::invokeMethod(this, [this, wsid, signalJson]() {
            if (!shuttingDown_) php_.sendSignal(wsid, signalJson);
        }, Qt::QueuedConnection);
    };
    cb.onConnected = [shortId]() {
        oviora::log::info("gecit", std::format("wsid={} webrtc connected", shortId));
    };
    cb.onDisconnected = [this, wsid = job.wsid, shortId](const std::string& reason) {
        oviora::log::info("gecit", std::format("wsid={} webrtc ended ({})", shortId, reason));
        QMetaObject::invokeMethod(this, [this, wsid]() {
            stopSession(wsid, "webrtc disconnected", true);
        }, Qt::QueuedConnection);
    };
    cb.onPliRequested = [weak = std::weak_ptr<ActiveSession>(session)]() {
        if (auto s = weak.lock()) {
            s->idrRequested.store(true, std::memory_order_relaxed);
        }
    };
    cb.onKumanda = [weak = std::weak_ptr<ActiveSession>(session)](std::span<const std::uint8_t> data) {
        if (auto s = weak.lock()) {
            std::lock_guard lock(s->inputMutex);
            const auto res = parseKumandaPacket(data, s->seqTracker, s->controller);
            if (res == KumandaParseResult::UpdatedState || res == KumandaParseResult::UpdatedTouches) {
                s->lastInput100ns = oviora::remoteplay::monotonic100ns();
            }
        }
    };
    cb.onBye = [this, wsid = job.wsid, shortId]() {
        oviora::log::info("gecit", std::format("wsid={} bye received from browser", shortId));
        QMetaObject::invokeMethod(this, [this, wsid]() {
            stopSession(wsid, "browser bye", true);
        }, Qt::QueuedConnection);
    };

    session->webrtc = std::make_shared<WebRtcGatewaySession>(job.wsid, config_, std::move(cb));
    // Contract v3 G: before any signal of this wsid is handled (same thread), so the first offer decides.
    const VideoCodec wantedCodec = parseVideoCodec(job.codec).value_or(VideoCodec::H264);
    session->webrtc->setRequestedVideoCodec(wantedCodec);

    {
        std::lock_guard lock(sessionsMutex_);
        sessions_.emplace(job.wsid, session);
    }

    // The ladder step snapped to what the PS5 can produce, for both sources; the congestion check suggests the next
    // lower step from it
    normalizeStartVideo(job);
    session->webrtc->setVideoProfileHint(job.width, job.height, job.fps, job.bitrateKbps);
    oviora::log::info("gecit", std::format("wsid={} starting ({}x{}@{} {}kbps codec={} mock={})",
                                           shortId, job.width, job.height, job.fps, job.bitrateKbps,
                                           videoCodecName(wantedCodec), mockMode));
    php_.sendState(job.wsid, "baglaniyor", "");

    session->ownerThread = std::jthread([this, session, startJob = std::move(job), mockMode](std::stop_token) mutable {
        if (mockMode) {
            runMockSourceOwner(session, std::move(startJob));
        } else {
            runRealPs5Owner(session, std::move(startJob));
        }
    });
}

void GatewaySessionManager::signalSession(const GwSignalJob& job) {
    std::shared_ptr<ActiveSession> session;
    {
        std::lock_guard lock(sessionsMutex_);
        const auto it = sessions_.find(job.wsid);
        if (it == sessions_.end()) return;
        session = it->second;
    }
    std::string err;
    if (!session->webrtc->handleRemoteSignal(job.data, &err)) {
        oviora::log::warn("gecit", std::format("wsid={} signal rejected: {}", session->shortId, err));
        php_.sendState(session->wsid, "hata", "WebRTC sinyalleşme hatası.");
        session->webrtc->sendError("WebRTC sinyalleşme hatası.");
        stopSession(session->wsid, "signal error", false);
    }
}

void GatewaySessionManager::stopSession(const std::string& wsid, const std::string& reason, bool notifyPhp) {
    std::shared_ptr<ActiveSession> session;
    {
        std::lock_guard lock(sessionsMutex_);
        const auto it = sessions_.find(wsid);
        if (it == sessions_.end()) return;
        session = std::move(it->second);
        sessions_.erase(it);
    }

    const auto durMs = std::chrono::duration_cast<std::chrono::milliseconds>(
        std::chrono::steady_clock::now() - session->startedAt).count();
    oviora::log::info("gecit", std::format("wsid={} stopping reason={} durationMs={}",
                                           session->shortId, reason.empty() ? "none" : reason, durMs));

    session->stopRequested.store(true);
    session->endedByGateway.store(true);
    if (session->webrtc) {
        // What it sent since the last stats tick still counts in the measured output
        const auto st = session->webrtc->stats();
        const std::uint64_t total = st.videoBytesSent + st.audioBytesSent;
        {
            std::lock_guard lock(capacityMutex_);
            stoppedBytes_ += total >= session->lastStatsBytes ? total - session->lastStatsBytes : 0;
        }
        session->webrtc->sendState("bitti");
    }
    if (notifyPhp) {
        php_.sendState(wsid, "bitti", "");
    }
    // Closing WebRTC and waiting for the PS5 side (backend.stop() can take long) happen off this thread: gw_poll and
    // every other session go on meanwhile (a stuck stop used to silence the gateway for PHP and fail all sessions)
    reapAsync(std::move(session));
}

void GatewaySessionManager::reapAsync(std::shared_ptr<ActiveSession> session) {
    {
        std::lock_guard lock(reapers_->mutex);
        ++reapers_->running;
    }
    std::thread([state = reapers_, s = std::move(session)]() mutable {
        const auto began = std::chrono::steady_clock::now();
        if (s->webrtc) s->webrtc->close();
        if (s->ownerThread.joinable()) {
            s->ownerThread.request_stop();
            s->ownerThread.join();
        }
        const auto tookMs = std::chrono::duration_cast<std::chrono::milliseconds>(std::chrono::steady_clock::now() - began).count();
        if (tookMs >= 2000) {
            oviora::log::warn("gecit", std::format("wsid={} stop took {} ms", s->shortId, tookMs));
        }
        s.reset();
        {
            std::lock_guard lock(state->mutex);
            --state->running;
        }
        state->cv.notify_all();
    }).detach();
}

void GatewaySessionManager::publishStats() {
    struct Entry {
        std::string wsid;
        int kbps = 0;
        double fps = 0.0;
        int rttMs = -1;
        double loss = 0.0;
        std::string codec;  // what the session really sends ("" until decided)
    };
    std::vector<Entry> batch;
    const auto now = std::chrono::steady_clock::now();
    std::uint64_t sentBytes = 0;
    std::uint64_t reservedKbps = 0;
    std::size_t congested = 0;
    std::size_t sessionCount = 0;
    {
        std::lock_guard lock(sessionsMutex_);
        batch.reserve(sessions_.size());
        sessionCount = sessions_.size();
        for (const auto& [wsid, s] : sessions_) {
            const auto st = s->webrtc->stats();
            const double sec = std::chrono::duration<double>(now - s->lastStatsAt).count();
            const std::uint64_t totalBytes = st.videoBytesSent + st.audioBytesSent;
            const std::uint64_t deltaBytes = totalBytes >= s->lastStatsBytes ? totalBytes - s->lastStatsBytes : 0;
            sentBytes += deltaBytes;
            reservedKbps += s->reservedKbps;
            if (st.rttMs > 0 && (s->bestRttMs <= 0 || st.rttMs < s->bestRttMs)) s->bestRttMs = st.rttMs;
            if (CapacityEstimator::sessionCongested(st.rttMs, s->bestRttMs, std::max(s->lastPs5Loss.load(), st.rrLoss))) ++congested;
            const std::uint64_t deltaFrames = st.videoFramesSent >= s->lastStatsFrames ? st.videoFramesSent - s->lastStatsFrames : 0;
            const int kbps = sec > 0.05 ? static_cast<int>(std::llround((double(deltaBytes) * 8.0 / 1000.0) / sec)) : 0;
            const double fps = sec > 0.05 ? (double(deltaFrames) / sec) : 0.0;
            s->lastStatsAt = now;
            s->lastStatsBytes = totalBytes;
            s->lastStatsFrames = st.videoFramesSent;

            // The browser's own loss (its receiver reports) when known, else what the PS5 path lost
            const double loss = st.rrLoss >= 0.0 ? st.rrLoss : s->lastPs5Loss.load();
            const auto codec = s->webrtc->videoCodec();
            batch.push_back({wsid, kbps, std::round(fps * 10.0) / 10.0, st.rttMs, loss,
                             codec ? (*codec == VideoCodec::H265 ? "h265" : "h264") : ""});
            oviora::log::info("gecit-stats", std::format("wsid={} kbps={} fps={:.1f} rttMs={} loss={:.3f}",
                                                         s->shortId, kbps, fps, st.rttMs, s->lastPs5Loss.load()));
        }
    }
    for (const auto& e : batch) {
        php_.sendStats(e.wsid, e.kbps, e.fps, e.rttMs, e.loss, e.codec);
    }

    // The admission budget (sozlesme 2 B): what went out on the sessions and on the card, over the last ~10 s
    const auto nicNow = nicOutOctets();
    CapacityReport cap;
    {
        std::lock_guard lock(capacityMutex_);
        std::optional<std::uint64_t> nicDelta;
        if (nicNow && lastNicOctets_ && *nicNow >= *lastNicOctets_) nicDelta = *nicNow - *lastNicOctets_;
        lastNicOctets_ = nicNow;
        const double sec = std::chrono::duration<double>(now - lastCapacityAt_).count();
        lastCapacityAt_ = now;
        const bool wasSaturated = capacity_.report().saturated;
        capacity_.tick(sec, sentBytes + std::exchange(stoppedBytes_, 0), nicDelta, reservedKbps, sessionCount, congested);
        cap = capacity_.report();
        if (cap.saturated != wasSaturated) {
            oviora::log::warn("gecit-kapasite", std::format("hat {} capKbps={} upKbps={} nicKbps={} oturum={} sikisik={}",
                                                            cap.saturated ? "dolu" : "rahatladi", cap.capKbps, cap.measuredUpKbps,
                                                            cap.nicUpKbps, cap.sessions, congested));
        }
    }
    if (!shuttingDown_) php_.sendCapacity(cap);
}

void GatewaySessionManager::reportStage(const std::shared_ptr<ActiveSession>& session, int connectStage) {
    const std::string_view name = webConnectStage(connectStage);
    static constexpr std::string_view kOrder[] = {"psn", "uyandir", "baglanti", "goruntu"};
    const auto it = std::find(std::begin(kOrder), std::end(kOrder), name);
    if (it == std::end(kOrder)) return;
    const int rank = static_cast<int>(it - std::begin(kOrder)) + 1;
    // Only forward, only before the picture: a step out of order or after "canli" is not sent
    int prev = session->stageRank.load();
    do {
        if (rank <= prev) return;
    } while (!session->stageRank.compare_exchange_weak(prev, rank));
    if (session->stopRequested.load() || session->canliSent.load()) return;
    oviora::log::info("gecit", std::format("wsid={} asama {}", session->shortId, name));
    QMetaObject::invokeMethod(this, [this, weak = std::weak_ptr<ActiveSession>(session), stage = std::string(name)]() {
        const auto s = weak.lock();
        if (!s || shuttingDown_ || s->stopRequested.load() || s->canliSent.load()) return;
        php_.sendState(s->wsid, "baglaniyor", "", stage);
    }, Qt::QueuedConnection);
}

void GatewaySessionManager::runRealPs5Owner(const std::shared_ptr<ActiveSession>& session, GwStartJob job) {
    // Contract v3 G: the PS5 is asked for the codec the browser's offer accepted. An H.264 job never waits;
    // an H.265 one waits for the offer (normally already here) at most kCodecDecisionWait, then H.264.
    const VideoCodec codec = parseVideoCodec(job.codec).value_or(VideoCodec::H264) == VideoCodec::H265
        ? session->webrtc->waitForVideoCodec(kCodecDecisionWait)
        : session->webrtc->lockVideoCodec(VideoCodec::H264);
    if (session->stopRequested.load()) {
        job.wipeToken();
        return;
    }
    {
        std::lock_guard cLock(session->cacheMutex);
        session->videoCache.setCodec(codec);
    }
    oviora::log::info("gecit", std::format("wsid={} PS5 video codec {}", session->shortId, videoCodecName(codec)));

    oviora::remoteplay::NativeConnectRequest req;
    // The ladder step (1080p/720p/540p, 30/60 fps) snapped to what the PS5 session can produce; the bit rate is what
    // the admission budget counted
    req.video.width = job.width;      // normalized in startSession
    req.video.height = job.height;
    req.video.fps = job.fps;
    req.video.bitrateKbps = std::clamp(job.bitrateKbps, 1000u, 100000u);
    req.video.codec = toRemoteplayCodec(codec); // H.264 or H.265 SDR, never HDR (contract v3 G)
    req.viewOnly = false;
    req.adaptiveResolution = false; // Contract: adaptive resolution off.

    auto route = std::make_shared<oviora::remoteplay::PsnRoute>();
    route->duid = job.psnDuid;
    route->token = std::move(job.psnToken);
    if (const auto aid = oviora::remoteplay::accountIdFromBase64(job.psnAccountIdB64)) {
        route->accountId = *aid;
    }
    req.psn = route;
    job.wipeToken();

    auto inbox = std::make_shared<oviora::remoteplay::SessionInbox>();
    auto inboxToken = inbox->begin(oviora::remoteplay::monotonic100ns());
    inbox->streamProfile(req.video);

    oviora::remoteplay::MediaRelayCallbacks relay;
    relay.onVideo = [session, this](oviora::remoteplay::SampleKind kind,
                                    std::span<const std::uint8_t> bytes,
                                    std::uint32_t, std::uint32_t, bool idr, bool lostOrRecovered) {
        if (session->stopRequested.load(std::memory_order_relaxed)) return;
        std::optional<std::vector<std::uint8_t>> outPacket;
        {
            std::lock_guard cLock(session->cacheMutex);
            if (kind == oviora::remoteplay::SampleKind::CodecConfig) {
                session->videoCache.setConfig(bytes);
                return;
            }
            outPacket = session->videoCache.processAccessUnit(bytes, idr, lostOrRecovered);
            if (lostOrRecovered || (session->videoCache.waitingForIdr() && !idr)) {
                session->idrRequested.store(true, std::memory_order_relaxed);
            }
        }
        if (outPacket && !outPacket->empty()) {
            if (session->webrtc->sendVideoFrame(*outPacket) && !session->canliSent.exchange(true)) {
                oviora::log::info("gecit", std::format("wsid={} first frame sent (canli)", session->shortId));
                session->webrtc->sendState("canli");
                QMetaObject::invokeMethod(this, [this, wsid = session->wsid]() {
                    if (!shuttingDown_) php_.sendState(wsid, "canli", "");
                }, Qt::QueuedConnection);
            }
        }
    };
    relay.onAudio = [session](std::span<const std::uint8_t> opusPacket,
                              std::uint32_t, std::uint32_t, std::uint32_t frameSize) {
        if (session->stopRequested.load(std::memory_order_relaxed)) return;
        session->webrtc->sendAudioPacket(opusPacket, frameSize > 0 ? frameSize : 480u);
    };
    // The connecting steps for the play page (gw_state stage); Chiaki's threads call this, a weak pointer: the
    // backend may report one more step while the session is being reaped
    relay.onStage = [this, weak = std::weak_ptr<ActiveSession>(session)](oviora::remoteplay::ConnectStage stage) {
        if (const auto s = weak.lock()) reportStage(s, static_cast<int>(stage));
    };

    oviora::remoteplay::ChiakiBackend backend;
    const auto startRes = backend.start(req, inboxToken, false, std::move(relay));

    // Wipe PSN token from memory immediately after Chiaki consumes it.
    if (!route->token.empty()) {
        SecureZeroMemory(route->token.data(), route->token.size());
        route->token.clear();
    }
    req.psn.reset();
    route.reset();

    if (!startRes.ok) {
        const auto nativeSnap = backend.snapshot();
        const auto inboxSnap = inbox->quickSnapshot();
        const std::string errMsg = mapFailureMessage(nativeSnap, inboxSnap);
        oviora::log::warn("gecit", std::format("wsid={} ps5 start failed op={} code={} quit={}",
                                               session->shortId, startRes.operation, startRes.code, nativeSnap.lastQuitReason));
        session->webrtc->sendError(errMsg);
        session->webrtc->sendState("hata");
        QMetaObject::invokeMethod(this, [this, wsid = session->wsid, errMsg]() {
            if (!shuttingDown_) php_.sendState(wsid, "hata", errMsg);
            stopSession(wsid, "ps5 start failed", false);
        }, Qt::QueuedConnection);
        return;
    }

    const auto timer = std::unique_ptr<void, decltype(&CloseHandle)>(
        CreateWaitableTimerExW(nullptr, nullptr, CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, TIMER_ALL_ACCESS),
        &CloseHandle);
    auto nextController = std::chrono::steady_clock::now();
    auto lastIdrSent = std::chrono::steady_clock::now() - std::chrono::seconds(1);
    auto nextLossReport = std::chrono::steady_clock::now();

    while (!session->stopRequested.load(std::memory_order_relaxed)) {
        const auto now = std::chrono::steady_clock::now();
        const auto hostNow = oviora::remoteplay::monotonic100ns();

        if (session->idrRequested.exchange(false, std::memory_order_relaxed)) {
            if (now - lastIdrSent >= std::chrono::milliseconds(500)) {
                // Refused while the PS5 stream is not up yet (PSN still punching): kept for when it is
                if (backend.requestIdr().ok) lastIdrSent = now;
                else session->idrRequested.store(true, std::memory_order_relaxed);
            } else {
                session->idrRequested.store(true, std::memory_order_relaxed);
            }
        }

        if (now >= nextController) {
            oviora::remoteplay::ControllerState state{};
            {
                std::lock_guard lock(session->inputMutex);
                // 100 ms staleness rule (same as desktop RemotePlaySessionSource).
                if (session->lastInput100ns > 0 && (hostNow - session->lastInput100ns) <= 1000000) {
                    state = session->controller;
                } else {
                    session->controller = {};
                }
            }
            (void)backend.submitController(state);
            nextController = now + std::chrono::milliseconds(4);
        }

        // The browser's loss goes to the PS5 with the gateway's own, once a second: its encoder lowers the bit rate
        // on a weak browser line without a reconnect (below 1 % is noise, not reported)
        if (now >= nextLossReport) {
            const double loss = session->webrtc->stats().rrLoss;
            (void)backend.setDownstreamLoss(loss >= 0.01 ? loss : 0.0);
            nextLossReport = now + std::chrono::seconds(1);
        }

        const auto fb = backend.takeFeedback();
        if (fb.rumble) {
            session->webrtc->sendRumble(fb.left, fb.right);
        }

        const auto nativeSnap = backend.snapshot();
        session->lastPs5Loss.store(nativeSnap.packetLoss, std::memory_order_relaxed);
        const auto inboxSnap = inbox->quickSnapshot();
        if (inboxSnap.state == oviora::remoteplay::SessionState::Failed ||
            inboxSnap.state == oviora::remoteplay::SessionState::LoginPinRequired) {
            const std::string errMsg = mapFailureMessage(nativeSnap, inboxSnap);
            const bool normalEnd = (nativeSnap.lastQuitReason == 12);
            const std::string stateStr = normalEnd ? "bitti" : "hata";
            oviora::log::warn("gecit", std::format("wsid={} ps5 ended state={} quitReason={} appReason={:#x}",
                                                   session->shortId, stateStr, nativeSnap.lastQuitReason, nativeSnap.applicationReason));
            if (!normalEnd) session->webrtc->sendError(errMsg);
            session->webrtc->sendState(stateStr);
            QMetaObject::invokeMethod(this, [this, wsid = session->wsid, stateStr, errMsg]() {
                if (!shuttingDown_) php_.sendState(wsid, stateStr, stateStr == "hata" ? errMsg : "");
                stopSession(wsid, "ps5 ended", false);
            }, Qt::QueuedConnection);
            break;
        }

        const auto waitUs = std::clamp<std::int64_t>(
            std::chrono::duration_cast<std::chrono::microseconds>(nextController - std::chrono::steady_clock::now()).count(),
            100, 4000);
        if (timer) {
            LARGE_INTEGER due;
            due.QuadPart = -waitUs * 10;
            if (SetWaitableTimer(timer.get(), &due, 0, nullptr, nullptr, FALSE)) {
                WaitForSingleObject(timer.get(), 20);
            } else {
                Sleep(1);
            }
        } else {
            Sleep(1);
        }
    }

    inbox->invalidate();
    const auto stopRes = backend.stop();
    if (stopRes.ok) {
        inbox->finishStop();
    }
}

void GatewaySessionManager::runMockSourceOwner(const std::shared_ptr<ActiveSession>& session, GwStartJob job) {
    job.wipeToken();
    // Same codec decision as a PS5 session when both streams exist; otherwise the one there is.
    const bool wantH265 = parseVideoCodec(job.codec).value_or(VideoCodec::H264) == VideoCodec::H265;
    VideoCodec codec = VideoCodec::H264;
    if (wantH265 && !mockFramesH265_.empty() && !mockFrames_.empty()) {
        codec = session->webrtc->waitForVideoCodec(kCodecDecisionWait);
    } else {
        const bool h265 = !mockFramesH265_.empty() && (wantH265 || mockFrames_.empty());
        codec = session->webrtc->lockVideoCodec(h265 ? VideoCodec::H265 : VideoCodec::H264);
    }
    const auto& mockFrames = codec == VideoCodec::H265 ? mockFramesH265_ : mockFrames_;
    {
        std::lock_guard cLock(session->cacheMutex);
        session->videoCache.setCodec(codec);
    }
    oviora::log::info("gecit", std::format("wsid={} mock video codec {}", session->shortId, videoCodecName(codec)));
    // The same connecting steps a PS5 session reports, quickly (tests and the play page's step display)
    for (const auto stage : {oviora::remoteplay::ConnectStage::PsnReach, oviora::remoteplay::ConnectStage::PsnPunch,
                             oviora::remoteplay::ConnectStage::PsnData, oviora::remoteplay::ConnectStage::Connected}) {
        if (session->stopRequested.load()) break;
        reportStage(session, static_cast<int>(stage));
        std::this_thread::sleep_for(std::chrono::milliseconds(60));
    }
    if (mockFrames.empty()) {
        const std::string errMsg = "Deneme video dosyası yüklenemedi.";
        session->webrtc->sendError(errMsg);
        session->webrtc->sendState("hata");
        QMetaObject::invokeMethod(this, [this, wsid = session->wsid, errMsg]() {
            if (!shuttingDown_) php_.sendState(wsid, "hata", errMsg);
            stopSession(wsid, "mock file missing", false);
        }, Qt::QueuedConnection);
        return;
    }

    const auto timer = std::unique_ptr<void, decltype(&CloseHandle)>(
        CreateWaitableTimerExW(nullptr, nullptr, CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, TIMER_ALL_ACCESS),
        &CloseHandle);

    constexpr std::uint8_t kOpusSilence20ms[3] = {0xFC, 0xFF, 0xFE};
    const auto frameInterval = std::chrono::microseconds(16667); // 60 fps
    const auto audioInterval = std::chrono::milliseconds(20);
    auto nextVideo = std::chrono::steady_clock::now();
    auto nextAudio = nextVideo;
    std::size_t frameIdx = 0;

    while (!session->stopRequested.load(std::memory_order_relaxed)) {
        const auto now = std::chrono::steady_clock::now();

        if (!session->webrtc->isVideoReady()) {
            Sleep(10);
            nextVideo = std::chrono::steady_clock::now();
            nextAudio = nextVideo;
            continue;
        }

        if (session->idrRequested.exchange(false, std::memory_order_relaxed)) {
            std::lock_guard cLock(session->cacheMutex);
            session->videoCache.requireKeyframe();
            // Jump to the next IDR frame (or frame 0) so the browser gets a keyframe immediately.
            bool jumped = false;
            for (std::size_t k = 0; k < mockFrames.size(); ++k) {
                const std::size_t cand = (frameIdx + k) % mockFrames.size();
                if (mockFrames[cand].isIdr) {
                    frameIdx = cand;
                    jumped = true;
                    break;
                }
            }
            if (!jumped) frameIdx = 0;
        }

        if (now >= nextVideo) {
            const auto& f = mockFrames[frameIdx];
            frameIdx = (frameIdx + 1) % mockFrames.size();
            std::optional<std::vector<std::uint8_t>> pkt;
            {
                std::lock_guard cLock(session->cacheMutex);
                if (!f.configBytes.empty()) session->videoCache.setConfig(f.configBytes);
                pkt = session->videoCache.processAccessUnit(f.frameBytes, f.isIdr, false);
            }
            if (pkt && !pkt->empty()) {
                if (session->webrtc->sendVideoFrame(*pkt) && !session->canliSent.exchange(true)) {
                    oviora::log::info("gecit", std::format("wsid={} mock first frame sent (canli)", session->shortId));
                    session->webrtc->sendState("canli");
                    QMetaObject::invokeMethod(this, [this, wsid = session->wsid]() {
                        if (!shuttingDown_) php_.sendState(wsid, "canli", "");
                    }, Qt::QueuedConnection);
                }
            }
            nextVideo += frameInterval;
            if (nextVideo < now - std::chrono::milliseconds(100)) nextVideo = now + frameInterval;
        }

        if (now >= nextAudio) {
            session->webrtc->sendAudioPacket(kOpusSilence20ms, 960u);
            nextAudio += audioInterval;
            if (nextAudio < now - std::chrono::milliseconds(100)) nextAudio = now + audioInterval;
        }

        const auto nextWake = std::min(nextVideo, nextAudio);
        const auto waitUs = std::clamp<std::int64_t>(
            std::chrono::duration_cast<std::chrono::microseconds>(nextWake - std::chrono::steady_clock::now()).count(),
            200, 16667);
        if (timer) {
            LARGE_INTEGER due;
            due.QuadPart = -waitUs * 10;
            if (SetWaitableTimer(timer.get(), &due, 0, nullptr, nullptr, FALSE)) {
                WaitForSingleObject(timer.get(), 20);
            } else {
                Sleep(1);
            }
        } else {
            Sleep(1);
        }
    }
    if (const int delayMs = g_mockOwnerExitDelayMs.load(); delayMs > 0) {
        std::this_thread::sleep_for(std::chrono::milliseconds(delayMs));
    }
}

bool GatewaySessionManager::shutdownAll(std::chrono::milliseconds wait) {
    shuttingDown_ = true;
    if (statsTimer_) statsTimer_->stop();
    std::vector<std::string> ids;
    {
        std::lock_guard lock(sessionsMutex_);
        ids.reserve(sessions_.size());
        for (const auto& [wsid, _] : sessions_) ids.push_back(wsid);
    }
    for (const auto& id : ids) {
        stopSession(id, "gateway shutdown", false);
    }
    std::unique_lock lock(reapers_->mutex);
    const bool done = reapers_->cv.wait_for(lock, wait, [this]() { return reapers_->running == 0; });
    if (!done) {
        oviora::log::warn("gecit", std::format("{} oturum {} ms icinde durmadi", reapers_->running, wait.count()));
    }
    return done;
}

} // namespace oviora::gecit
