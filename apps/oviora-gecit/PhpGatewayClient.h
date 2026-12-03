// SPDX-License-Identifier: GPL-3.0-only
#pragma once

#include "DataChannelProtocol.h"
#include "GatewayConfig.h"

#include <QNetworkAccessManager>
#include <QNetworkRequest>
#include <QObject>
#include <QTimer>

#include <cstdint>
#include <functional>
#include <string>
#include <string_view>
#include <utility>
#include <vector>

namespace oviora::gecit {

// What the gateway tells PHP every 5 s (gw_capacity, sozlesme 2 B): the admission budget and what is in use.
struct CapacityReport {
    std::uint64_t capKbps = 0;         // min(uplink_kbps, measured clean output) x 0.7
    std::uint64_t usedKbps = 0;        // open sessions' kbps x 1.2
    std::uint64_t measuredUpKbps = 0;  // what the sessions sent, last ~10 s
    std::uint64_t nicUpKbps = 0;       // the whole network card's output, last ~10 s (0: unknown)
    std::size_t sessions = 0;
    std::size_t maxSessions = 0;       // safety ceiling
    bool saturated = false;            // the line looked full on the last tick
};

// HTTP client talking to PHP `api.php`: the main node over 127.0.0.1, a remote node over HTTPS (sozlesme 3 H).
// Every request carries `X-Oviora-Gecit` (the node's key) and `X-Oviora-Dugum` (its name). Must live on the Qt main thread.
class PhpGatewayClient final : public QObject {
    Q_OBJECT
public:
    explicit PhpGatewayClient(const GatewayConfig& config, QObject* parent = nullptr);
    ~PhpGatewayClient() override;

    void setOnJobs(std::function<void(std::vector<GwJob>)> callback) { onJobs_ = std::move(callback); }

    void startPolling();
    void stopPolling();

    void sendSignal(std::string_view wsid, std::string_view dataJson);
    // stage: while "baglaniyor", the step with the PS5 (webConnectStage: psn / uyandir / baglanti / goruntu); empty: none
    void sendState(std::string_view wsid, std::string_view state, std::string_view error, std::string_view stage = {});
    // The gw_state request body (pure, for the tests)
    static std::string stateBody(std::string_view wsid, std::string_view state, std::string_view error, std::string_view stage = {});
    // codec: what the session really sends ("h264"/"h265"; empty: not decided yet)
    void sendStats(std::string_view wsid, int kbps, double fps, int rttMs, double loss, std::string_view codec = {});
    void sendCapacity(const CapacityReport& report);

    // The headers every request carries (name, value); the key's value is the key itself: never log these.
    static std::vector<std::pair<QByteArray, QByteArray>> requestHeaders(const QByteArray& key, const QByteArray& node);

private:
    QNetworkRequest makeRequest(int timeoutMs) const;
    void scheduleNextPoll(int delayMs);
    void pollOnce();
    void postAction(const std::string& jsonBody, const char* opTag, int timeoutMs = 4000);

    std::string apiUrl_;
    QByteArray keyHeader_;
    QByteArray nodeHeader_;
    std::string publicAddress_;
    QNetworkAccessManager* net_ = nullptr;
    QTimer* pollTimer_ = nullptr;
    QNetworkReply* activePoll_ = nullptr;
    std::function<void(std::vector<GwJob>)> onJobs_;
    std::int64_t lastEventId_ = 0;
    bool polling_ = false;
    int consecutiveErrors_ = 0;
};

} // namespace oviora::gecit
