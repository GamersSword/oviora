// SPDX-License-Identifier: GPL-3.0-only
#pragma once

#include <cstddef>
#include <cstdint>
#include <filesystem>
#include <string>
#include <string_view>
#include <vector>

namespace oviora::gecit {

struct GatewayConfig {
    std::string apiUrl = "http://127.0.0.1:8080/api.php";
    std::filesystem::path keyFilePath;
    std::uint16_t udpBegin = 50000;
    std::uint16_t udpEnd = 50100;
    std::vector<std::string> stunServers = {"stun:stun.l.google.com:19302"};
    // Safety ceiling of sessions (CPU, ports); the real limit is the kbps budget below (sozlesme 2 B, PHP admission)
    std::size_t maxSessions = 40;
    // The server's outbound port speed (gecit.ini uplink_kbps): budget = min(this, measured clean output) x 0.7
    std::uint64_t uplinkKbps = 1000000;
    // Several gateways (sozlesme 3 H): this gateway's node name (gecit.ini dugum; "ana" = the main server's own gateway,
    // which talks to api.php over 127.0.0.1) and its public address (genel_adres, optional, shown on the admin page).
    // A remote node uses api=https://oviora.tr/api.php and its own key; it signs every request with its name.
    std::string nodeName = "ana";
    std::string publicAddress;
    std::string gatewayKey;

    bool apiUsesTls() const noexcept { return apiUrl.rfind("https://", 0) == 0; }

    GatewayConfig() = default;
    ~GatewayConfig();
    GatewayConfig(const GatewayConfig&) = delete;
    GatewayConfig& operator=(const GatewayConfig&) = delete;
    GatewayConfig(GatewayConfig&&) noexcept;
    GatewayConfig& operator=(GatewayConfig&&) noexcept;

    void wipeKey() noexcept;
};

// Loads gecit.ini (creating defaults if missing when allowMissingIni is true)
// and reads the gateway shared key from anahtar_dosyasi.
bool loadGatewayConfig(const std::filesystem::path& iniPath,
                       const std::filesystem::path& exeDir,
                       GatewayConfig& out,
                       std::string* error = nullptr,
                       bool requireKeyFile = true);

// A node name gecit.ini / PHP accept: [a-z0-9][a-z0-9-]{0,31}
bool isValidNodeName(std::string_view name) noexcept;
// An IPv4 (dotted quad) or IPv6 address, for genel_adres
bool isValidIpAddress(std::string_view text) noexcept;

// Pure parser for INI text (also unit-testable without disk I/O).
bool parseGatewayIniText(std::string_view text,
                         const std::filesystem::path& exeDir,
                         GatewayConfig& out,
                         std::string* error = nullptr);

} // namespace oviora::gecit
