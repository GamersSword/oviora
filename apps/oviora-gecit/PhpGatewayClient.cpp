// SPDX-License-Identifier: GPL-3.0-only
#include "PhpGatewayClient.h"

#include "oviora/Log.h"
#include "oviora/platform/SecretWipe.h"

#include <QNetworkReply>
#include <QNetworkRequest>
#include <QUrl>

#include <nlohmann/json.hpp>
#include <windows.h>

#include <algorithm>
#include <format>

namespace oviora::gecit {

PhpGatewayClient::PhpGatewayClient(const GatewayConfig& config, QObject* parent)
    : QObject(parent),
      apiUrl_(config.apiUrl),
      keyHeader_(QByteArray::fromStdString(config.gatewayKey)),
      nodeHeader_(QByteArray::fromStdString(config.nodeName)),
      publicAddress_(config.publicAddress),
      net_(new QNetworkAccessManager(this)),
      pollTimer_(new QTimer(this)) {
    pollTimer_->setSingleShot(true);
    connect(pollTimer_, &QTimer::timeout, this, &PhpGatewayClient::pollOnce);
}

PhpGatewayClient::~PhpGatewayClient() {
    stopPolling();
    SecretWipe::wipe(keyHeader_);
}

std::vector<std::pair<QByteArray, QByteArray>> PhpGatewayClient::requestHeaders(const QByteArray& key, const QByteArray& node) {
    std::vector<std::pair<QByteArray, QByteArray>> h;
    h.emplace_back(QByteArrayLiteral("X-Oviora-Gecit"), key);
    // The main node ("ana") may send its name too: PHP takes it by address + gecit.key as before
    if (!node.isEmpty()) h.emplace_back(QByteArrayLiteral("X-Oviora-Dugum"), node);
    // A plain name for the CDN in front of the site (a remote node comes through it)
    h.emplace_back(QByteArrayLiteral("User-Agent"), QByteArrayLiteral("OvioraGecit/1"));
    return h;
}

QNetworkRequest PhpGatewayClient::makeRequest(int timeoutMs) const {
    QNetworkRequest req{QUrl(QString::fromStdString(apiUrl_))};
    req.setHeader(QNetworkRequest::ContentTypeHeader, QByteArrayLiteral("application/json"));
    for (const auto& [name, value] : requestHeaders(keyHeader_, nodeHeader_)) req.setRawHeader(name, value);
    req.setTransferTimeout(timeoutMs);
    return req;
}

void PhpGatewayClient::startPolling() {
    if (polling_) return;
    polling_ = true;
    consecutiveErrors_ = 0;
    scheduleNextPoll(0);
}

void PhpGatewayClient::stopPolling() {
    polling_ = false;
    if (pollTimer_) pollTimer_->stop();
    if (activePoll_) {
        activePoll_->abort();
        activePoll_->deleteLater();
        activePoll_ = nullptr;
    }
}

void PhpGatewayClient::scheduleNextPoll(int delayMs) {
    if (!polling_) return;
    pollTimer_->start(std::max(0, delayMs));
}

void PhpGatewayClient::pollOnce() {
    if (!polling_ || activePoll_) return;

    const QNetworkRequest req = makeRequest(5000);

    const std::string body = nlohmann::json{{"a", "gw_poll"}, {"after", lastEventId_}}.dump();
    QNetworkReply* reply = net_->post(req, QByteArray::fromStdString(body));
    activePoll_ = reply;

    connect(reply, &QNetworkReply::finished, this, [this, reply]() {
        if (activePoll_ == reply) activePoll_ = nullptr;
        const auto netErr = reply->error();
        const int httpStatus = reply->attribute(QNetworkRequest::HttpStatusCodeAttribute).toInt();
        QByteArray raw = reply->readAll();
        reply->deleteLater();

        if (!polling_) {
            SecretWipe::wipe(raw);
            return;
        }

        if (netErr != QNetworkReply::NoError || httpStatus >= 400) {
            SecretWipe::wipe(raw);
            ++consecutiveErrors_;
            if (consecutiveErrors_ == 1 || consecutiveErrors_ % 10 == 0) {
                oviora::log::warn("gecit-php",
                                  std::format("gw_poll failed http={} err={} count={}",
                                              httpStatus, int(netErr), consecutiveErrors_));
            }
            const int backoff = std::min(2000, 300 * consecutiveErrors_);
            scheduleNextPoll(backoff);
            return;
        }

        consecutiveErrors_ = 0;
        std::string parseErr;
        auto parsed = parseGwPollResponse(std::string_view(raw.constData(), std::size_t(raw.size())), &parseErr);
        // Wipe response buffer right after parsing because `start` jobs contain PSN tokens.
        SecretWipe::wipe(raw);

        if (!parsed) {
            oviora::log::warn("gecit-php", std::format("gw_poll parse error: {}", parseErr));
            scheduleNextPoll(500);
            return;
        }

        if (parsed->last > lastEventId_) {
            lastEventId_ = parsed->last;
        }
        if (!parsed->jobs.empty() && onJobs_) {
            onJobs_(std::move(parsed->jobs));
        }
        scheduleNextPoll(0);
    });
}

void PhpGatewayClient::postAction(const std::string& jsonBody, const char* opTag, int timeoutMs) {
    const QNetworkRequest req = makeRequest(timeoutMs);

    QNetworkReply* reply = net_->post(req, QByteArray::fromStdString(jsonBody));
    connect(reply, &QNetworkReply::finished, this, [reply, tag = std::string(opTag)]() {
        const auto err = reply->error();
        const int http = reply->attribute(QNetworkRequest::HttpStatusCodeAttribute).toInt();
        reply->deleteLater();
        if (err != QNetworkReply::NoError || http >= 400) {
            oviora::log::warn("gecit-php", std::format("{} failed http={} err={}", tag, http, int(err)));
        }
    });
}

void PhpGatewayClient::sendSignal(std::string_view wsid, std::string_view dataJson) {
    auto parsedData = nlohmann::json::parse(dataJson, nullptr, false);
    if (parsedData.is_discarded()) return;
    const nlohmann::json body = {
        {"a", "gw_signal"},
        {"wsid", wsid},
        {"data", std::move(parsedData)}
    };
    postAction(body.dump(), "gw_signal");
}

std::string PhpGatewayClient::stateBody(std::string_view wsid, std::string_view state, std::string_view error, std::string_view stage) {
    nlohmann::json body = {
        {"a", "gw_state"},
        {"wsid", wsid},
        {"state", state},
        {"error", error}
    };
    if (!stage.empty()) body["stage"] = stage;
    return body.dump();
}

void PhpGatewayClient::sendState(std::string_view wsid, std::string_view state, std::string_view error, std::string_view stage) {
    postAction(stateBody(wsid, state, error, stage), "gw_state");
}

void PhpGatewayClient::sendStats(std::string_view wsid, int kbps, double fps, int rttMs, double loss, std::string_view codec) {
    nlohmann::json body = {
        {"a", "gw_stats"},
        {"wsid", wsid},
        {"kbps", kbps},
        {"fps", fps},
        {"rtt_ms", rttMs},
        {"loss", loss}
    };
    if (!codec.empty()) body["codec"] = codec;
    postAction(body.dump(), "gw_stats");
}

void PhpGatewayClient::sendCapacity(const CapacityReport& report) {
    const nlohmann::json body = {
        {"a", "gw_capacity"},
        {"cap_kbps", report.capKbps},
        {"used_kbps", report.usedKbps},
        {"measured_up_kbps", report.measuredUpKbps},
        {"nic_up_kbps", report.nicUpKbps},
        {"sessions", report.sessions},
        {"max_sessions", report.maxSessions},
        {"addr", publicAddress_}
    };
    postAction(body.dump(), "gw_capacity");
}

} // namespace oviora::gecit
