// SPDX-License-Identifier: GPL-3.0-only
#include "DataChannelProtocol.h"
#include "GatewayConfig.h"
#include "GatewaySessionManager.h"
#include "PhpGatewayClient.h"
#include "H264RelayCache.h"
#include "WebRtcGatewaySession.h"
#include "oviora/remoteplay/ChiakiBackend.h"

#include <cstdint>
#include <cstdlib>
#include <cstring>
#include <filesystem>
#include <QCoreApplication>
#include <QHostAddress>
#include <QSslSocket>
#include <QTcpServer>
#include <QTcpSocket>

#include <chrono>
#include <format>
#include <fstream>
#include <algorithm>
#include <atomic>
#include <memory>
#include <iostream>
#include <string>
#include <string_view>
#include <thread>
#include <vector>

#define CHECK(expr)                                                               \
    do {                                                                          \
        if (!(expr)) {                                                            \
            std::cerr << "CHECK FAILED at line " << __LINE__ << ": " #expr "\n"; \
            std::exit(1);                                                         \
        }                                                                         \
    } while (false)

using namespace oviora::gecit;
using oviora::remoteplay::ControllerState;

namespace {

std::vector<std::uint8_t> makeType1Packet(std::uint8_t seq,
                                          std::uint16_t buttons,
                                          std::int16_t lx,
                                          std::int16_t ly,
                                          std::int16_t rx,
                                          std::int16_t ry,
                                          std::uint8_t l2,
                                          std::uint8_t r2) {
    std::vector<std::uint8_t> buf(14, 0);
    buf[0] = 1;
    buf[1] = seq;
    buf[2] = static_cast<std::uint8_t>(buttons & 0xFFu);
    buf[3] = static_cast<std::uint8_t>((buttons >> 8) & 0xFFu);
    auto writeI16 = [&](std::size_t off, std::int16_t v) {
        std::uint16_t u = 0;
        std::memcpy(&u, &v, 2);
        buf[off] = static_cast<std::uint8_t>(u & 0xFFu);
        buf[off + 1] = static_cast<std::uint8_t>((u >> 8) & 0xFFu);
    };
    writeI16(4, lx);
    writeI16(6, ly);
    writeI16(8, rx);
    writeI16(10, ry);
    buf[12] = l2;
    buf[13] = r2;
    return buf;
}

void testKumandaBinaryParsing() {
    KumandaSeqTracker tracker;
    ControllerState state;

    // 1. Valid type 1 packet with negative sticks and PS + Cross buttons
    const auto p1 = makeType1Packet(254, ControllerState::Cross | ControllerState::PS,
                                    -32768, 32767, -1234, 5678, 200, 99);
    CHECK(parseKumandaPacket(p1, tracker, state) == KumandaParseResult::UpdatedState);
    CHECK(state.inputActive);
    CHECK(state.buttons == (ControllerState::Cross | ControllerState::PS));
    CHECK(state.leftX == -32768 && state.leftY == 32767);
    CHECK(state.rightX == -1234 && state.rightY == 5678);
    CHECK(state.l2 == 200 && state.r2 == 99);

    // 2. Sequence 8-bit wraparound: 254 -> 255 -> 0 -> 1 accepted
    const auto p2 = makeType1Packet(255, ControllerState::Circle, 0, 0, 0, 0, 0, 0);
    CHECK(parseKumandaPacket(p2, tracker, state) == KumandaParseResult::UpdatedState);
    CHECK(state.buttons == ControllerState::Circle);

    const auto p3 = makeType1Packet(0, ControllerState::Triangle, 10, 20, 30, 40, 1, 2);
    CHECK(parseKumandaPacket(p3, tracker, state) == KumandaParseResult::UpdatedState);
    CHECK(state.buttons == ControllerState::Triangle);

    const auto p4 = makeType1Packet(1, ControllerState::Square, 100, -100, 0, 0, 255, 0);
    CHECK(parseKumandaPacket(p4, tracker, state) == KumandaParseResult::UpdatedState);
    CHECK(state.buttons == ControllerState::Square);

    // 3. Stale / duplicate sequences rejected and state untouched
    const auto dup = makeType1Packet(1, 0, 0, 0, 0, 0, 0, 0);
    CHECK(parseKumandaPacket(dup, tracker, state) == KumandaParseResult::StaleSeq);
    CHECK(state.buttons == ControllerState::Square);

    const auto oldWrap = makeType1Packet(255, 0, 0, 0, 0, 0, 0, 0);
    CHECK(parseKumandaPacket(oldWrap, tracker, state) == KumandaParseResult::StaleSeq);
    CHECK(state.buttons == ControllerState::Square);

    const auto tooFar = makeType1Packet(static_cast<std::uint8_t>(1 + 128), 0, 0, 0, 0, 0, 0, 0);
    CHECK(parseKumandaPacket(tooFar, tracker, state) == KumandaParseResult::StaleSeq);

    // 4. Malformed type 1 lengths
    const std::vector<std::uint8_t> shortT1(13, 1);
    const std::vector<std::uint8_t> longT1(15, 1);
    const std::vector<std::uint8_t> badType = {9, 0, 0};
    CHECK(parseKumandaPacket({}, tracker, state) == KumandaParseResult::Invalid);
    CHECK(parseKumandaPacket(shortT1, tracker, state) == KumandaParseResult::Invalid);
    CHECK(parseKumandaPacket(longT1, tracker, state) == KumandaParseResult::Invalid);
    CHECK(parseKumandaPacket(badType, tracker, state) == KumandaParseResult::Invalid);

    // 5. Type 2 touchpad packets: n=2, n=1, n=0, and malformed
    std::vector<std::uint8_t> t2Two = {
        2, 2,
        3, 0x00, 0x04, 0x20, 0x01, // id=3, x=1024, y=288
        7, 0xFF, 0x0F, 0xFF, 0x07  // id=7, x=4095 (clamped to 1919), y=2047 (clamped to 941)
    };
    CHECK(parseKumandaPacket(t2Two, tracker, state) == KumandaParseResult::UpdatedTouches);
    CHECK(state.buttons == ControllerState::Square); // gamepad state preserved
    CHECK(state.touches[0].id == 3 && state.touches[0].x == 1024 && state.touches[0].y == 288);
    CHECK(state.touches[1].id == 7 && state.touches[1].x == 1919 && state.touches[1].y == 941);

    std::vector<std::uint8_t> t2Release = {2, 0};
    CHECK(parseKumandaPacket(t2Release, tracker, state) == KumandaParseResult::UpdatedTouches);
    CHECK(state.touches[0].id == -1 && state.touches[1].id == -1);

    std::vector<std::uint8_t> t2BadCount = {2, 3, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 2, 0, 0, 0, 0};
    std::vector<std::uint8_t> t2Trunc = {2, 1, 0, 1, 2};
    CHECK(parseKumandaPacket(t2BadCount, tracker, state) == KumandaParseResult::Invalid);
    CHECK(parseKumandaPacket(t2Trunc, tracker, state) == KumandaParseResult::Invalid);
}

void testH264RelayCache() {
    H264RelayCache cache;
    const std::vector<std::uint8_t> spsPps = {
        0x00, 0x00, 0x00, 0x01, 0x67, 0x42, 0xE0, 0x1F,
        0x00, 0x00, 0x00, 0x01, 0x68, 0xCE, 0x3C, 0x80
    };
    const std::vector<std::uint8_t> pSlice = {0x00, 0x00, 0x00, 0x01, 0x41, 0x9A, 0x24};
    const std::vector<std::uint8_t> idrSlice = {0x00, 0x00, 0x00, 0x01, 0x65, 0x88, 0x84, 0x21};

    // P-frame before config and IDR must be dropped
    CHECK(!cache.processAccessUnit(pSlice, false, false).has_value());
    CHECK(cache.waitingForIdr());

    // IDR without cached SPS/PPS must wait
    CHECK(!cache.processAccessUnit(idrSlice, true, false).has_value());

    // Cache SPS/PPS
    cache.setConfig(spsPps);
    CHECK(cache.hasConfig());

    // IDR gets SPS/PPS prepended
    const auto firstOut = cache.processAccessUnit(idrSlice, true, false);
    CHECK(firstOut.has_value());
    CHECK(!cache.waitingForIdr());
    CHECK(firstOut->size() == spsPps.size() + idrSlice.size());
    CHECK(std::equal(spsPps.begin(), spsPps.end(), firstOut->begin()));
    CHECK(std::equal(idrSlice.begin(), idrSlice.end(), firstOut->begin() + std::ptrdiff_t(spsPps.size())));

    // Following P-frame goes out as-is (without SPS/PPS)
    const auto pOut = cache.processAccessUnit(pSlice, false, false);
    CHECK(pOut.has_value());
    CHECK(*pOut == pSlice);

    // Loss no longer freezes: lost/recovered frames are forwarded (desktop behaviour; the caller
    // asks the PS5 for an IDR), and the following frames keep flowing.
    const auto lossyOut = cache.processAccessUnit(pSlice, false, true);
    CHECK(lossyOut.has_value() && *lossyOut == pSlice);
    CHECK(!cache.waitingForIdr());
    CHECK(cache.lossyFramesForwarded() == 1);
    CHECK(cache.processAccessUnit(pSlice, false, false).has_value());

    // An explicit keyframe requirement (mock source jumping to an IDR) still gates.
    cache.requireKeyframe();
    CHECK(!cache.processAccessUnit(pSlice, false, false).has_value());
    const auto nextIdrOut = cache.processAccessUnit(idrSlice, true, false);
    CHECK(nextIdrOut.has_value());
    CHECK(nextIdrOut->size() == spsPps.size() + idrSlice.size());

    // Annex-B file splitter test
    std::vector<std::uint8_t> stream;
    stream.insert(stream.end(), spsPps.begin(), spsPps.end());
    stream.insert(stream.end(), idrSlice.begin(), idrSlice.end());
    stream.insert(stream.end(), pSlice.begin(), pSlice.end());
    const auto split = splitAnnexBFrames(stream);
    CHECK(split.size() == 2);
    CHECK(split[0].isIdr && split[0].configBytes == spsPps && split[0].frameBytes == idrSlice);
    CHECK(!split[1].isIdr && split[1].configBytes.empty() && split[1].frameBytes == pSlice);
}

void testContractJsonAndIni() {
    const char* pollJson = R"json({
        "last": 42,
        "jobs": [
            {
                "type": "start",
                "wsid": "0123456789abcdef0123456789abcdef",
                "psn": {
                    "duid": "0011223344556677",
                    "account_id": "AQAAAAAAAAA=",
                    "token": "secret-rp-token",
                    "nickname": "PS5-Oda"
                },
                "video": {
                    "width": 1920,
                    "height": 1080,
                    "fps": 60,
                    "kbps": 15000,
                    "codec": "h264"
                }
            },
            {
                "type": "signal",
                "wsid": "0123456789abcdef0123456789abcdef",
                "data": {"type": "offer", "sdp": "v=0..."}
            },
            {
                "type": "stop",
                "wsid": "0123456789abcdef0123456789abcdef",
                "reason": "user"
            },
            {
                "type": "start",
                "wsid": "../bad-wsid",
                "psn": {"duid": "x", "account_id": "y", "token": "z"}
            }
        ]
    })json";

    std::string err;
    auto parsed = parseGwPollResponse(pollJson, &err);
    CHECK(parsed.has_value());
    CHECK(parsed->last == 42);
    CHECK(parsed->jobs.size() == 3); // invalid wsid rejected
    CHECK(parsed->jobs[0].type == GwJob::Type::Start);
    CHECK(parsed->jobs[0].start.psnToken == "secret-rp-token");
    CHECK(parsed->jobs[0].start.width == 1920 && parsed->jobs[0].start.fps == 60);
    CHECK(parsed->jobs[1].type == GwJob::Type::Signal);
    CHECK(parsed->jobs[1].signal.wsid == "0123456789abcdef0123456789abcdef");
    CHECK(parsed->jobs[1].signal.data.value("type", "") == "offer");
    CHECK(parsed->jobs[2].type == GwJob::Type::Stop);
    CHECK(parsed->jobs[2].stop.reason == "user");

    CHECK(parseKontrolMessage(R"({"t":"idr"})") == KontrolIncomingType::Idr);
    CHECK(parseKontrolMessage(R"({"t":"bye"})") == KontrolIncomingType::Bye);
    CHECK(parseKontrolMessage(R"({"t":"other"})") == KontrolIncomingType::Unknown);
    CHECK(parseKontrolMessage("not json") == KontrolIncomingType::Unknown);
    CHECK(makeKontrolRumbleJson(12, 240) == R"({"l":12,"r":240,"t":"rumble"})");
    CHECK(makeKontrolIdrJson() == R"({"t":"idr"})");

    GatewayConfig cfg;
    const std::string ini =
        "api=http://127.0.0.1:9000/api.php\n"
        "anahtar_dosyasi=..\\gizli\\test.key\n"
        "udp=51000-51050\n"
        "stun=stun:stun.example.org:3478\n"
        "en_cok_oturum=8\n";
    CHECK(parseGatewayIniText(ini, std::filesystem::path(L"C:\\srv\\gecit"), cfg, &err));
    CHECK(cfg.apiUrl == "http://127.0.0.1:9000/api.php");
    CHECK(cfg.udpBegin == 51000 && cfg.udpEnd == 51050);
    CHECK(cfg.maxSessions == 8);
    CHECK(cfg.stunServers.size() == 1 && cfg.stunServers[0] == "stun:stun.example.org:3478");

    GatewayConfig badCfg;
    CHECK(!parseGatewayIniText("udp=80-90\n", std::filesystem::path(L"C:\\srv"), badCfg, &err));

    // SDP H.264 / Opus payload type negotiation
    rtc::Description::Video v("0", rtc::Description::Direction::RecvOnly);
    v.addVP8Codec(96);
    v.addH264Codec(102, "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42001f");
    v.addH264Codec(104, "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f");
    v.addH264Codec(106, "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=640c1f");
    const int chosenVideoPt = WebRtcGatewaySession::selectH264PayloadType(v);
    CHECK(chosenVideoPt == 106); // Unknown stream = PS5 High: Constrained High beats Baseline

    rtc::Description::Audio a("1", rtc::Description::Direction::RecvOnly);
    a.addPCMUCodec(0);
    a.addOpusCodec(111);
    CHECK(WebRtcGatewaySession::selectOpusPayloadType(a) == 111);

    rtc::Description::Video v265("0", rtc::Description::Direction::RecvOnly);
    v265.addH264Codec(96);
    v265.addH265Codec(98);
    CHECK(WebRtcGatewaySession::selectH265PayloadType(v265) == 98);
}

std::vector<std::uint8_t> hexBytes(std::string_view hex) {
    std::vector<std::uint8_t> out;
    for (std::size_t i = 0; i + 1 < hex.size(); i += 2) {
        out.push_back(static_cast<std::uint8_t>(std::stoi(std::string(hex.substr(i, 2)), nullptr, 16)));
    }
    return out;
}

void testSpsAndProfileSelection() {
    // SPS of the e2e test stream (x264 High@4.0, 1920x1080 coded as 1088 + cropping).
    const auto sps = hexBytes("67640028acd940780227e5c05a80808120000003002000000781e30632c");
    const auto info = parseH264Sps(sps);
    CHECK(info.has_value());
    CHECK(info->profileIdc == 0x64 && info->constraintFlags == 0x00 && info->levelIdc == 0x28);
    CHECK(info->width == 1920 && info->height == 1080);
    CHECK(!parseH264Sps(hexBytes("68ce3c80")).has_value()); // PPS is not an SPS

    const auto cbSps = hexBytes("6742e01f");
    const auto cbInfo = parseH264Sps(cbSps); // Truncated: profile triple only, size unknown
    CHECK(cbInfo.has_value() && cbInfo->profileIdc == 0x42 && cbInfo->constraintFlags == 0xE0 && cbInfo->width == 0);

    // Access unit scan stops at the first slice and finds the SPS.
    std::vector<std::uint8_t> au = {0, 0, 0, 1};
    au.insert(au.end(), sps.begin(), sps.end());
    const std::vector<std::uint8_t> rest = {0, 0, 0, 1, 0x68, 0xCE, 0x3C, 0x80, 0, 0, 1, 0x65, 0x88, 0x84};
    au.insert(au.end(), rest.begin(), rest.end());
    const auto scan = scanH264AccessUnit(au);
    CHECK(scan.hasSlice && scan.idr);
    CHECK(scan.sps.size() == sps.size() && std::equal(sps.begin(), sps.end(), scan.sps.begin()));
    const std::vector<std::uint8_t> p = {0, 0, 1, 0x41, 0x9A};
    const auto pScan = scanH264AccessUnit(p);
    CHECK(pScan.hasSlice && !pScan.idr && pScan.sps.empty());

    // Chrome-like offer.
    rtc::Description::Video chrome("0", rtc::Description::Direction::RecvOnly);
    chrome.addH264Codec(102, "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42001f");
    chrome.addH264Codec(103, "level-asymmetry-allowed=1;packetization-mode=0;profile-level-id=42001f");
    chrome.addH264Codec(104, "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f");
    chrome.addH264Codec(108, "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=4d001f");
    chrome.addH264Codec(112, "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=64001f");
    chrome.addH264Codec(114, "level-asymmetry-allowed=1;packetization-mode=0;profile-level-id=64001f");
    chrome.addH264Codec(116, "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=f4001f");
    CHECK(WebRtcGatewaySession::selectH264PayloadType(chrome, *info) == 112);   // High stream -> High
    CHECK(WebRtcGatewaySession::selectH264PayloadType(chrome) == 112);          // unknown -> High
    CHECK(WebRtcGatewaySession::selectH264PayloadType(chrome, *cbInfo) == 104); // CB stream -> CB
    H264SpsInfo mainSps{0x4D, 0x40, 0x2A, 1280, 720};
    CHECK(WebRtcGatewaySession::selectH264PayloadType(chrome, mainSps) == 108);

    // Safari-like offer: only Constrained High and Constrained Baseline.
    rtc::Description::Video safari("0", rtc::Description::Direction::RecvOnly);
    safari.addH264Codec(96, "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=640c1f");
    safari.addH264Codec(97, "level-asymmetry-allowed=1;packetization-mode=0;profile-level-id=640c1f");
    safari.addH264Codec(98, "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f");
    CHECK(WebRtcGatewaySession::selectH264PayloadType(safari, *info) == 96);
    CHECK(WebRtcGatewaySession::selectH264PayloadType(safari, *cbInfo) == 98);
}

std::vector<std::uint8_t> rtcpHeader(std::uint8_t countOrFmt, std::uint8_t pt, std::size_t totalLen) {
    const std::uint16_t words = static_cast<std::uint16_t>(totalLen / 4 - 1);
    return {static_cast<std::uint8_t>(0x80 | countOrFmt), pt, static_cast<std::uint8_t>(words >> 8), static_cast<std::uint8_t>(words & 0xFF)};
}

void putBe32(std::vector<std::uint8_t>& b, std::uint32_t v) {
    b.push_back(static_cast<std::uint8_t>(v >> 24));
    b.push_back(static_cast<std::uint8_t>(v >> 16));
    b.push_back(static_cast<std::uint8_t>(v >> 8));
    b.push_back(static_cast<std::uint8_t>(v));
}

void testRtcpFeedbackParsing() {
    constexpr std::uint32_t video = 0x56494431u;
    constexpr std::uint32_t other = 0x11223344u;

    // PLI (PT 206 FMT 1)
    auto pli = rtcpHeader(1, 206, 12);
    putBe32(pli, 1);
    putBe32(pli, video);
    auto fb = WebRtcGatewaySession::parseRtcpFeedback(pli, video);
    CHECK(fb.plis == 1 && fb.firs == 0);
    CHECK(WebRtcGatewaySession::parseRtcpFeedback(pli, other).plis == 0);

    // Modern FIR (RFC 5104: PT 206 FMT 4, media SSRC field 0, target in FCI); rtc::PliHandler ignores it.
    auto fir = rtcpHeader(4, 206, 20);
    putBe32(fir, 1);
    putBe32(fir, 0);
    putBe32(fir, video);
    putBe32(fir, 0x07000000u); // seq 7
    fb = WebRtcGatewaySession::parseRtcpFeedback(fir, video);
    CHECK(fb.firs == 1 && fb.plis == 0);
    CHECK(WebRtcGatewaySession::parseRtcpFeedback(fir, other).firs == 0);

    // Legacy FIR (PT 196)
    auto legacy = rtcpHeader(0, 196, 8);
    putBe32(legacy, video);
    CHECK(WebRtcGatewaySession::parseRtcpFeedback(legacy, video).firs == 1);

    // Compound: RR with a report block for us + generic NACK (PID + 3 bits in BLP) + REMB
    std::vector<std::uint8_t> compound = rtcpHeader(1, 201, 32);
    putBe32(compound, 1);           // sender SSRC
    putBe32(compound, video);       // block SSRC
    putBe32(compound, 0x40000010u); // fraction lost 64/256, cumulative 16
    putBe32(compound, 1000);        // highest seq
    putBe32(compound, 90);          // jitter
    putBe32(compound, 0xAABBCCDDu); // LSR
    putBe32(compound, 0x00010000u); // DLSR = 1 s
    auto nack = rtcpHeader(1, 205, 16);
    putBe32(nack, 1);
    putBe32(nack, video);
    putBe32(nack, (500u << 16) | 0x0007u);
    compound.insert(compound.end(), nack.begin(), nack.end());
    auto remb = rtcpHeader(15, 206, 24);
    putBe32(remb, 1);
    putBe32(remb, 0);
    remb.insert(remb.end(), {'R', 'E', 'M', 'B'});
    remb.insert(remb.end(), {1, static_cast<std::uint8_t>(3u << 2), 0x13, 0x88}); // 5000 << 3 = 40000 bps
    putBe32(remb, video);
    compound.insert(compound.end(), remb.begin(), remb.end());
    fb = WebRtcGatewaySession::parseRtcpFeedback(compound, video);
    CHECK(fb.hasReport);
    CHECK(fb.fractionLost == 0.25);
    CHECK(fb.jitter == 90 && fb.lastSr == 0xAABBCCDDu && fb.delaySinceSr == 0x00010000u);
    CHECK(fb.nackedPackets == 4);
    CHECK(fb.rembBps.has_value() && *fb.rembBps == 40000u);
    CHECK(fb.plis == 0 && fb.firs == 0);

    // Truncated / garbage input never reads out of bounds.
    std::vector<std::uint8_t> trunc(compound.begin(), compound.begin() + 20);
    fb = WebRtcGatewaySession::parseRtcpFeedback(trunc, video);
    CHECK(!fb.hasReport);
    CHECK(WebRtcGatewaySession::parseRtcpFeedback(std::vector<std::uint8_t>{0xFF, 0xFF}, video).plis == 0);

    // ICE ufrag helpers (reconnect detection).
    CHECK(WebRtcGatewaySession::sdpIceUfrag("v=0\r\na=ice-ufrag:AbC1\r\na=ice-pwd:x\r\n") == "AbC1");
    CHECK(WebRtcGatewaySession::sdpIceUfrag("v=0\r\n").empty());
    CHECK(WebRtcGatewaySession::candidateUfrag("candidate:1 1 udp 2122260223 10.0.0.2 5000 typ host generation 0 ufrag AbC1 network-id 1") == "AbC1");
    CHECK(WebRtcGatewaySession::candidateUfrag("candidate:1 1 udp 2122260223 10.0.0.2 5000 typ host").empty());
}

void testKontrolV2AndQualityLadder() {
    BrowserStatsReport st;
    CHECK(parseKontrolMessage(R"({"t":"stats","loss":0.03,"jitter_ms":12.5,"fps":59.8,"decode_ms":4})", &st) == KontrolIncomingType::Stats);
    CHECK(st.loss == 0.03 && st.jitterMs == 12.5 && st.fps == 59.8 && st.decodeMs == 4.0);
    CHECK(parseKontrolMessage(R"({"t":"stats","loss":7,"fps":"x"})", &st) == KontrolIncomingType::Stats);
    CHECK(st.loss == -1.0 && st.fps == -1.0 && st.jitterMs == -1.0);
    CHECK(parseKontrolMessage(std::string(5000, ' ')) == KontrolIncomingType::Unknown);

    CHECK(makeKontrolNetJson(12345, 42, 0.01234) == R"({"kbps":12345,"loss":0.012,"rtt_ms":42,"t":"net"})");
    CHECK(makeKontrolSuggestJson("720p60") == R"({"q":"720p60","t":"suggest"})");
    CHECK(makeKontrolQualityJson("720p60", "ag") == R"({"q":"720p60","t":"quality","why":"ag"})");

    CHECK(findQualityStep("720p30") && findQualityStep("720p30")->kbps == 6000);
    CHECK(!findQualityStep("4k"));
    CHECK(lowerQualityStep("1080p60")->label == "720p60");
    CHECK(lowerQualityStep("1080p30")->label == "720p30");
    CHECK(lowerQualityStep("720p60")->label == "540p60");
    CHECK(lowerQualityStep("720p30")->label == "540p60");
    CHECK(lowerQualityStep("540p60") == nullptr);
    CHECK(qualityLabelFor(1920, 1080, 60) == "1080p60");
    CHECK(qualityLabelFor(1280, 720, 30) == "720p30");
    CHECK(qualityLabelFor(960, 540, 30) == "540p60");

    GwStartJob j;
    j.quality = "540p60";
    j.width = 1920; j.height = 1080; j.fps = 60; j.bitrateKbps = 15000;
    auto step = normalizeStartVideo(j);
    CHECK(step.label == "540p60" && j.width == 960 && j.height == 540 && j.fps == 60 && j.bitrateKbps == 5000);
    GwStartJob k; // v1 job: only `video`, odd values snap to the nearest preset
    k.width = 1366; k.height = 768; k.fps = 50; k.bitrateKbps = 200000;
    step = normalizeStartVideo(k);
    CHECK(k.width == 1280 && k.height == 720 && k.fps == 60 && k.bitrateKbps == 100000 && k.quality == "720p60");
    GwStartJob m;
    m.quality = "720p30"; m.width = 1280; m.height = 720; m.fps = 30; m.bitrateKbps = 7000;
    normalizeStartVideo(m);
    CHECK(m.bitrateKbps == 7000); // The server-side kbps wins when `video` matches the label

    const char* poll = R"json({"jobs":[{"type":"start","wsid":"0123456789abcdef0123456789abcdef","quality":"720p30",
        "psn":{"duid":"00","account_id":"AQAAAAAAAAA=","token":"t"},"video":{"width":1280,"height":720,"fps":30,"kbps":6000,"quality":5}}]})json";
    auto parsed = parseGwPollResponse(poll);
    CHECK(parsed && parsed->jobs.size() == 1 && parsed->jobs[0].start.quality == "720p30");
    GwStartJob moved(std::move(parsed->jobs[0].start));
    CHECK(moved.quality == "720p30");
}

void testSessionLifecycle() {
    // Construct/close without a browser: the worker thread must stop promptly and no callback
    // may fire after close(). A second offer with a new ufrag rebuilds the PeerConnection.
    GatewayConfig cfg;
    cfg.stunServers.clear(); // No network beyond loopback in unit tests.
    cfg.udpBegin = 51200;
    cfg.udpEnd = 51300;
    std::atomic<int> ended{0};
    WebRtcSessionCallbacks cb;
    cb.onDisconnected = [&](const std::string&) { ended.fetch_add(1); };
    {
        WebRtcGatewaySession s("0123456789abcdef0123456789abcdef", cfg, cb);
        CHECK(!s.isVideoReady());
        const std::vector<std::uint8_t> frame = {0, 0, 0, 1, 0x65, 0x88};
        CHECK(!s.sendVideoFrame(frame)); // No track yet
        const auto st = s.stats();
        CHECK(!st.connected && !st.inGrace && st.reconnects == 0);
        std::string err;
        const std::string sdp1 =
            "v=0\r\no=- 1 2 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\na=group:BUNDLE 0\r\n"
            "m=application 9 UDP/DTLS/SCTP webrtc-datachannel\r\nc=IN IP4 0.0.0.0\r\na=mid:0\r\n"
            "a=ice-ufrag:aaaa\r\na=ice-pwd:aaaaaaaaaaaaaaaaaaaaaaaa\r\n"
            "a=fingerprint:sha-256 00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF\r\n"
            "a=setup:actpass\r\na=sctp-port:5000\r\n";
        CHECK(s.handleRemoteSignal({{"type", "offer"}, {"sdp", sdp1}}, &err));
        std::string sdp2 = sdp1;
        sdp2.replace(sdp2.find("ice-ufrag:aaaa"), 14, "ice-ufrag:bbbb");
        CHECK(s.handleRemoteSignal({{"candidate", "candidate:1 1 udp 1 127.0.0.1 9 typ host ufrag bbbb"}, {"mid", "0"}}, &err));
        CHECK(s.handleRemoteSignal({{"type", "offer"}, {"sdp", sdp2}}, &err));
        CHECK(s.stats().reconnects == 1 && s.stats().inGrace);
        s.close();
        CHECK(!s.handleRemoteSignal({{"type", "offer"}, {"sdp", sdp1}}, &err));
    }
    CHECK(ended.load() == 0);
}

// Contract v3 G: HEVC parameter sets, cache, splitter, SDP selection/answer and the codec decision.
void testHevcPassthrough() {
    // Real encoder output: x265 1080p60 Main (the e2e test-ps5.h265), NVENC 720p Main, x265 720p Main 10.
    const auto x265Vps = hexBytes("40010c01ffff01600000030090000003000003007bba0240");
    const auto x265Sps = hexBytes("42010101600000030090000003000003007ba003c08010e596ea4932bc05a020000003002000000781");
    const auto x265Pps = hexBytes("4401c172b46240");
    const auto nvencSps = hexBytes("420101016000000300900000030000030078a00280802e1f13965d29084645fd0c0404000003000400000300f1801779440002dc6c0000f42404");
    const auto main10Sps = hexBytes("420101022000000300900000030000030078a00280802d1365959a4932bc05a020000003002000000781");

    const auto sps = parseH265Sps(x265Sps);
    CHECK(sps.has_value());
    CHECK(sps->profileSpace == 0 && sps->profileIdc == 1 && sps->tierFlag == 0 && sps->levelIdc == 123);
    CHECK(sps->width == 1920 && sps->height == 1080 && sps->bitDepthLuma == 8); // 1088 coded, conformance window
    const auto vps = parseH265Vps(x265Vps);
    CHECK(vps.has_value() && vps->profileIdc == 1 && vps->levelIdc == 123 && vps->width == 0);
    const auto nv = parseH265Sps(nvencSps);
    CHECK(nv.has_value() && nv->profileIdc == 1 && nv->levelIdc == 120 && nv->width == 1280 && nv->height == 720);
    const auto m10 = parseH265Sps(main10Sps);
    CHECK(m10.has_value() && m10->profileIdc == 2 && m10->bitDepthLuma == 10 && m10->width == 1280 && m10->height == 720);
    CHECK(!parseH265Sps(x265Pps).has_value() && !parseH265Sps(x265Vps).has_value() && !parseH265Vps(x265Sps).has_value());
    CHECK(!parseH265Sps(hexBytes("67640028acd9")).has_value()); // H.264 SPS
    CHECK(!parseH265Sps(hexBytes("4201")).has_value());          // Truncated

    const auto annexB = [](std::initializer_list<const std::vector<std::uint8_t>*> nals) {
        std::vector<std::uint8_t> out;
        for (const auto* n : nals) {
            out.insert(out.end(), {0, 0, 0, 1});
            out.insert(out.end(), n->begin(), n->end());
        }
        return out;
    };
    const std::vector<std::uint8_t> idrNal = {0x28, 0x01, 0xAF, 0x15, 0x08}; // IDR_N_LP (20), as the PS5 sends
    const std::vector<std::uint8_t> idrRadl = {0x26, 0x01, 0xAF, 0x15};      // IDR_W_RADL (19)
    const std::vector<std::uint8_t> craNal = {0x2A, 0x01, 0xAF, 0x15};       // CRA (21): not a clean entry
    const std::vector<std::uint8_t> pNal = {0x02, 0x01, 0xD0, 0x09, 0x7E};   // TRAIL_R (1)
    const std::vector<std::uint8_t> pNal2 = {0x02, 0x01, 0xD0, 0x11, 0xFF};
    const auto config = annexB({&x265Vps, &x265Sps, &x265Pps});
    const auto idrAu = annexB({&idrNal});
    const auto pAu = annexB({&pNal});

    // Access unit scan: parameter sets found, keyframe rule = remoteplay::inspectAnnexB.
    const auto withPs = annexB({&x265Vps, &x265Sps, &x265Pps, &idrNal});
    const auto scan = scanAccessUnit(withPs, VideoCodec::H265);
    CHECK(scan.hasSlice && scan.idr);
    CHECK(scan.sps.size() == x265Sps.size() && std::equal(x265Sps.begin(), x265Sps.end(), scan.sps.begin()));
    CHECK(scan.vps.size() == x265Vps.size() && std::equal(x265Vps.begin(), x265Vps.end(), scan.vps.begin()));
    CHECK(scanAccessUnit(annexB({&idrRadl}), VideoCodec::H265).idr);
    CHECK(!scanAccessUnit(annexB({&craNal}), VideoCodec::H265).idr);
    const auto pScan = scanAccessUnit(pAu, VideoCodec::H265);
    CHECK(pScan.hasSlice && !pScan.idr && pScan.sps.empty() && pScan.vps.empty());
    CHECK(!scanAccessUnit(pAu, VideoCodec::H264).idr); // 0x02 read as H.264 type 2 slice, never an IDR

    // Cache: VPS/SPS/PPS (sent once by the PS5) go in front of every IDR.
    VideoRelayCache cache(VideoCodec::H265);
    CHECK(!cache.processAccessUnit(pAu, false).has_value()); // Before the first keyframe
    CHECK(!cache.processAccessUnit(idrAu, true).has_value()); // Keyframe without parameter sets
    cache.setConfig(pAu);                                     // Not a config: ignored
    CHECK(!cache.hasConfig());
    cache.setConfig(config);
    CHECK(cache.hasConfig());
    const auto out = cache.processAccessUnit(idrAu, true);
    CHECK(out.has_value() && out->size() == config.size() + idrAu.size());
    CHECK(std::equal(config.begin(), config.end(), out->begin()));
    const auto pOut = cache.processAccessUnit(pAu, false, true);
    CHECK(pOut.has_value() && *pOut == pAu && cache.lossyFramesForwarded() == 1);
    const auto inBand = cache.processAccessUnit(withPs, true); // Already carries them: unchanged
    CHECK(inBand.has_value() && *inBand == withPs);
    cache.setCodec(VideoCodec::H264); // Codec switch drops the H.265 parameter sets
    CHECK(!cache.hasConfig() && cache.waitingForIdr() && cache.codec() == VideoCodec::H264);

    // Splitter (mock source): parameter sets once, IDR, two P frames.
    std::vector<std::uint8_t> stream = config;
    for (const auto* au : {&idrAu, &pAu}) stream.insert(stream.end(), au->begin(), au->end());
    const auto p2 = annexB({&pNal2});
    stream.insert(stream.end(), p2.begin(), p2.end());
    const auto split = splitAnnexBFrames(stream, VideoCodec::H265);
    CHECK(split.size() == 3);
    CHECK(split[0].isIdr && split[0].configBytes == config && split[0].frameBytes == idrAu);
    CHECK(!split[1].isIdr && split[1].configBytes.empty() && split[1].frameBytes == pAu);
    CHECK(!split[2].isIdr && split[2].frameBytes == p2);

    // Codec names / start job.
    CHECK(parseVideoCodec("h265") == VideoCodec::H265 && parseVideoCodec("HEVC") == VideoCodec::H265);
    CHECK(parseVideoCodec("h264") == VideoCodec::H264 && !parseVideoCodec("vp9").has_value());
    CHECK(toRemoteplayCodec(VideoCodec::H265) == oviora::remoteplay::Codec::H265);
    CHECK(normalizeStartCodec("H265") == "h265" && normalizeStartCodec("hevc") == "h265" && normalizeStartCodec("av1") == "h264");
    {
        const auto poll = parseGwPollResponse(R"({"jobs":[
            {"type":"start","wsid":"aa","psn":{"duid":"d","account_id":"a","token":"t"},"video":{"codec":"h265"}},
            {"type":"start","wsid":"bb","psn":{"duid":"d","account_id":"a","token":"t"},"video":{"codec":null}},
            {"type":"start","wsid":"cc","psn":{"duid":"d","account_id":"a","token":"t"}}]})");
        CHECK(poll.has_value() && poll->jobs.size() == 3);
        CHECK(poll->jobs[0].start.codec == "h265" && poll->jobs[1].start.codec == "h264" && poll->jobs[2].start.codec == "h264");
    }

    // SDP: Chrome-like H.265 offer (Main + Main 10, level 6.0, SRST).
    rtc::Description::Video chrome("0", rtc::Description::Direction::RecvOnly);
    chrome.addH264Codec(96, "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=64001f");
    chrome.addH265Codec(98, "level-id=180;profile-id=2;tier-flag=0;tx-mode=SRST");
    chrome.addH265Codec(100, "level-id=180;profile-id=1;tier-flag=0;tx-mode=SRST");
    CHECK(WebRtcGatewaySession::selectH265PayloadType(chrome) == 100);       // Unknown stream = PS5 Main
    CHECK(WebRtcGatewaySession::selectH265PayloadType(chrome, sps) == 100);
    CHECK(WebRtcGatewaySession::selectH265PayloadType(chrome, m10) == 98);   // A Main 10 stream needs Main 10
    rtc::Description::Video only10("0", rtc::Description::Direction::RecvOnly);
    only10.addH265Codec(98, "profile-id=2");
    CHECK(WebRtcGatewaySession::selectH265PayloadType(only10, sps) == 98);   // Main 10 decoders decode Main
    rtc::Description::Video mrst("0", rtc::Description::Direction::RecvOnly);
    mrst.addH265Codec(98, "profile-id=1;tx-mode=MRST");
    CHECK(WebRtcGatewaySession::selectH265PayloadType(mrst) == -1);
    rtc::Description::Video safari("0", rtc::Description::Direction::RecvOnly); // fmtp-less = RFC 7798 defaults
    safari.addH264Codec(96);
    safari.addH265Codec(104);
    CHECK(WebRtcGatewaySession::selectH265PayloadType(safari) == 104);
    rtc::Description::Video noHevc("0", rtc::Description::Direction::RecvOnly);
    noHevc.addH264Codec(96);
    CHECK(WebRtcGatewaySession::selectH265PayloadType(noHevc) == -1);

    CHECK(WebRtcGatewaySession::h265LevelIdFor(1920, 1080, 60, 15000) == 123);
    CHECK(WebRtcGatewaySession::h265LevelIdFor(1920, 1080, 30, 10000) == 120);
    CHECK(WebRtcGatewaySession::h265LevelIdFor(1280, 720, 60, 10000) == 120);
    CHECK(WebRtcGatewaySession::h265LevelIdFor(1280, 720, 30, 6000) == 93);
    CHECK(WebRtcGatewaySession::h265LevelIdFor(960, 540, 60, 5000) == 93);
    CHECK(WebRtcGatewaySession::h265LevelIdFor(1920, 1080, 60, 30000) == 153); // Bit rate drives the level too
    CHECK(WebRtcGatewaySession::h265AnswerFmtp({"level-id=180;profile-id=1;tier-flag=0;tx-mode=SRST"}, 123) ==
          "level-id=123;profile-id=1;tier-flag=0;tx-mode=SRST");
    CHECK(WebRtcGatewaySession::h265AnswerFmtp({"profile-id=1"}, 120) == "profile-id=1;level-id=120");
    CHECK(WebRtcGatewaySession::h265AnswerFmtp({"level-id=180; profile-id=1"}, 0) == "level-id=180;profile-id=1");

    // Codec decision on a real PeerConnection (no network): offer -> answer.
    GatewayConfig cfg;
    cfg.stunServers.clear();
    cfg.udpBegin = 51310;
    cfg.udpEnd = 51400;
    const std::string offerH265 =
        "v=0\r\no=- 1 2 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\na=group:BUNDLE 0 1\r\n"
        "m=video 9 UDP/TLS/RTP/SAVPF 96 98 100\r\nc=IN IP4 0.0.0.0\r\na=mid:0\r\na=recvonly\r\na=rtcp-mux\r\n"
        "a=ice-ufrag:aaaa\r\na=ice-pwd:aaaaaaaaaaaaaaaaaaaaaaaa\r\n"
        "a=fingerprint:sha-256 00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF\r\n"
        "a=setup:actpass\r\n"
        "a=rtpmap:96 H264/90000\r\na=fmtp:96 level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=64001f\r\n"
        "a=rtcp-fb:96 nack pli\r\n"
        "a=rtpmap:98 H265/90000\r\na=fmtp:98 level-id=180;profile-id=2;tier-flag=0;tx-mode=SRST\r\n"
        "a=rtpmap:100 H265/90000\r\na=fmtp:100 level-id=180;profile-id=1;tier-flag=0;tx-mode=SRST\r\n"
        "a=rtcp-fb:100 nack\r\na=rtcp-fb:100 nack pli\r\na=rtcp-fb:100 ccm fir\r\na=rtcp-fb:100 transport-cc\r\n"
        "m=application 9 UDP/DTLS/SCTP webrtc-datachannel\r\nc=IN IP4 0.0.0.0\r\na=mid:1\r\n"
        "a=ice-ufrag:aaaa\r\na=ice-pwd:aaaaaaaaaaaaaaaaaaaaaaaa\r\n"
        "a=fingerprint:sha-256 00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF\r\n"
        "a=setup:actpass\r\na=sctp-port:5000\r\n";
    std::string offerH264 = offerH265;
    offerH264.replace(offerH264.find(" 96 98 100\r\n"), 12, " 96\r\n");
    for (const char* drop : {"a=rtpmap:98 H265/90000\r\na=fmtp:98 level-id=180;profile-id=2;tier-flag=0;tx-mode=SRST\r\n",
                             "a=rtpmap:100 H265/90000\r\na=fmtp:100 level-id=180;profile-id=1;tier-flag=0;tx-mode=SRST\r\n",
                             "a=rtcp-fb:100 nack\r\na=rtcp-fb:100 nack pli\r\na=rtcp-fb:100 ccm fir\r\na=rtcp-fb:100 transport-cc\r\n"}) {
        offerH264.erase(offerH264.find(drop), std::strlen(drop));
    }
    const auto runOffer = [&](VideoCodec wanted, const std::string& offer, bool timeoutFirst, std::string* answer) {
        std::mutex m;
        WebRtcSessionCallbacks cb;
        cb.onLocalSignal = [&](const std::string& j) {
            const auto v = nlohmann::json::parse(j);
            if (v.value("type", "") == "answer") {
                std::lock_guard l(m);
                *answer = v.value("sdp", "");
            }
        };
        WebRtcGatewaySession s("0123456789abcdef0123456789abcdee", cfg, cb);
        s.setRequestedVideoCodec(wanted);
        s.setVideoProfileHint(1920, 1080, 60, 15000);
        CHECK(!s.videoCodec().has_value());
        if (timeoutFirst) CHECK(s.waitForVideoCodec(std::chrono::milliseconds(30)) == VideoCodec::H264);
        std::string err;
        CHECK(s.handleRemoteSignal({{"type", "offer"}, {"sdp", offer}}, &err));
        const auto codec = s.videoCodec();
        CHECK(codec.has_value());
        CHECK(s.waitForVideoCodec(std::chrono::milliseconds(0)) == *codec); // Already decided: no wait
        CHECK(s.lockVideoCodec(*codec == VideoCodec::H264 ? VideoCodec::H265 : VideoCodec::H264) == *codec); // Never changes
        s.close();
        std::lock_guard l(m);
        return *codec;
    };
    {
        std::string answer;
        CHECK(runOffer(VideoCodec::H265, offerH265, false, &answer) == VideoCodec::H265);
        CHECK(answer.find("a=rtpmap:100 H265/90000") != std::string::npos);
        CHECK(answer.find("a=fmtp:100 level-id=123;profile-id=1;tier-flag=0;tx-mode=SRST") != std::string::npos);
        CHECK(answer.find("H264/90000") == std::string::npos && answer.find("a=rtpmap:98 ") == std::string::npos);
        CHECK(answer.find("transport-cc") == std::string::npos && answer.find("a=rtcp-fb:100 nack pli") != std::string::npos);
    }
    {
        std::string answer; // The browser has no H.265: H.264 (and the PS5 is asked for H.264)
        CHECK(runOffer(VideoCodec::H265, offerH264, false, &answer) == VideoCodec::H264);
        CHECK(answer.find("a=rtpmap:96 H264/90000") != std::string::npos && answer.find("H265") == std::string::npos);
    }
    {
        std::string answer; // An H.264 job never takes H.265, even when offered
        CHECK(runOffer(VideoCodec::H264, offerH265, false, &answer) == VideoCodec::H264);
        CHECK(answer.find("a=rtpmap:96 H264/90000") != std::string::npos && answer.find("H265") == std::string::npos);
    }
    {
        std::string answer; // The offer came after the PS5 was started with H.264: the answer follows the PS5
        CHECK(runOffer(VideoCodec::H265, offerH265, true, &answer) == VideoCodec::H264);
        CHECK(answer.find("a=rtpmap:96 H264/90000") != std::string::npos && answer.find("H265") == std::string::npos);
    }
}

// The removed İzlet feature: PHP's old izlet_* / izle_* jobs and yid/iid signals are skipped, an old gecit.ini
// that still has en_cok_izleyici_mbps loads
void testRemovedIzletInputsIgnored() {
    const char* poll = R"json({
        "last": 100,
        "jobs": [
            {"type":"izlet_start","yid":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","video":{"codec":"h265"}},
            {"type":"izle_join","yid":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","iid":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"},
            {"type":"signal","yid":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","data":{"type":"offer","sdp":"v=0"}},
            {"type":"signal","iid":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","data":{"candidate":"cand","mid":"0"}},
            {"type":"izle_leave","iid":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","reason":"bye"},
            {"type":"izlet_stop","yid":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","reason":"owner"},
            {"type":"signal","wsid":"0123456789abcdef0123456789abcdef","yid":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
             "data":{"type":"offer","sdp":"v=0"}}
        ]
    })json";
    std::string err;
    auto parsed = parseGwPollResponse(poll, &err);
    CHECK(parsed.has_value());
    CHECK(parsed->last == 100);
    CHECK(parsed->jobs.size() == 1);
    CHECK(parsed->jobs[0].type == GwJob::Type::Signal);
    CHECK(parsed->jobs[0].signal.wsid == "0123456789abcdef0123456789abcdef");

    GatewayConfig cfg;
    CHECK(parseGatewayIniText("en_cok_izleyici_mbps=700\nen_cok_oturum=12\n", std::filesystem::path(L"C:\\srv"), cfg, &err));
    CHECK(cfg.maxSessions == 12);
}

// libdatachannel H.264 / H.265 packetizer -> depacketizer keeps a keyframe access unit whole
void testRtpPacketizerRoundTrip() {
    auto roundTrip = [](bool isH265, const rtc::binary& annexB) {
        auto rtpCfg = std::make_shared<rtc::RtpPacketizationConfig>(0x12345678u, "test", 96, 90000);
        std::shared_ptr<rtc::RtpPacketizer> pkt = isH265
            ? std::static_pointer_cast<rtc::RtpPacketizer>(
                  std::make_shared<rtc::H265RtpPacketizer>(rtc::NalUnit::Separator::StartSequence, rtpCfg, 500))
            : std::static_pointer_cast<rtc::RtpPacketizer>(
                  std::make_shared<rtc::H264RtpPacketizer>(rtc::NalUnit::Separator::StartSequence, rtpCfg, 500));

        rtc::message_vector outPackets;
        rtc::message_vector inMsgs;
        inMsgs.push_back(rtc::make_message(rtc::binary(annexB), std::make_shared<rtc::FrameInfo>(90000u)));
        pkt->outgoingChain(inMsgs, [&](rtc::message_ptr m) { outPackets.push_back(std::move(m)); });
        if (outPackets.empty()) outPackets = std::move(inMsgs);
        CHECK(outPackets.size() >= 3); // Fragmented into multiple RTP packets (FU-A / FU)

        std::shared_ptr<rtc::MediaHandler> depkt = isH265
            ? std::static_pointer_cast<rtc::MediaHandler>(
                  std::make_shared<rtc::H265RtpDepacketizer>(rtc::NalUnit::Separator::StartSequence))
            : std::static_pointer_cast<rtc::MediaHandler>(
                  std::make_shared<rtc::H264RtpDepacketizer>(rtc::NalUnit::Separator::StartSequence));

        rtc::binary reassembled;
        for (auto& m : outPackets) {
            rtc::message_vector step{m};
            depkt->incomingChain(step, [&](rtc::message_ptr rm) {
                if (rm && rm->frameInfo) reassembled = *rm;
            });
            for (const auto& r : step) {
                if (r && r->frameInfo) {
                    reassembled = *r;
                }
            }
        }
        CHECK(!reassembled.empty());
        const auto span = std::span<const std::uint8_t>(
            reinterpret_cast<const std::uint8_t*>(reassembled.data()), reassembled.size());
        const auto scan = scanAccessUnit(span, isH265 ? VideoCodec::H265 : VideoCodec::H264);
        CHECK(scan.hasSlice && scan.idr && !scan.sps.empty() && (!isH265 || !scan.vps.empty()));
    };

    // Large H.264 SPS + PPS + IDR (> 1500 bytes to force FU-A)
    rtc::binary h264Frame = {
        rtc::byte(0x00), rtc::byte(0x00), rtc::byte(0x00), rtc::byte(0x01), rtc::byte(0x67), rtc::byte(0x42), rtc::byte(0xE0), rtc::byte(0x1F),
        rtc::byte(0x00), rtc::byte(0x00), rtc::byte(0x00), rtc::byte(0x01), rtc::byte(0x68), rtc::byte(0xCE), rtc::byte(0x3C), rtc::byte(0x80),
        rtc::byte(0x00), rtc::byte(0x00), rtc::byte(0x00), rtc::byte(0x01), rtc::byte(0x65)
    };
    h264Frame.resize(h264Frame.size() + 1800, rtc::byte(0xAB));
    roundTrip(false, h264Frame);

    // Large H.265 VPS + SPS + PPS + IDR_W_RADL (> 1500 bytes to force FU)
    rtc::binary h265Frame = {
        rtc::byte(0x00), rtc::byte(0x00), rtc::byte(0x00), rtc::byte(0x01), rtc::byte(0x40), rtc::byte(0x01), rtc::byte(0x0C), rtc::byte(0x01),
        rtc::byte(0x00), rtc::byte(0x00), rtc::byte(0x00), rtc::byte(0x01), rtc::byte(0x42), rtc::byte(0x01), rtc::byte(0x01), rtc::byte(0x02),
        rtc::byte(0x00), rtc::byte(0x00), rtc::byte(0x00), rtc::byte(0x01), rtc::byte(0x44), rtc::byte(0x01), rtc::byte(0xC1), rtc::byte(0x72),
        rtc::byte(0x00), rtc::byte(0x00), rtc::byte(0x00), rtc::byte(0x01), rtc::byte(0x26), rtc::byte(0x01), rtc::byte(0xAA), rtc::byte(0xBB)
    };
    h265Frame.resize(h265Frame.size() + 1800, rtc::byte(0xCD));
    roundTrip(true, h265Frame);
}

// Admission budget (sozlesme 2 B): min(uplink, measured clean output) x 0.7, reservations kbps x 1.2
void testCapacityEstimator() {
    CHECK(CapacityEstimator::reserveKbps(10000) == 12000);
    CHECK(CapacityEstimator::reserveKbps(15000) == 18000);
    CHECK(CapacityEstimator::reserveKbps(5000) == 6000);

    CHECK(!CapacityEstimator::sessionCongested(100, 50, 0.0));   // +50 ms: not yet
    CHECK(CapacityEstimator::sessionCongested(140, 50, 0.0));    // +90 ms
    CHECK(CapacityEstimator::sessionCongested(500, 300, 0.0) == false);
    CHECK(CapacityEstimator::sessionCongested(601, 300, 0.0));   // twice its best
    CHECK(CapacityEstimator::sessionCongested(-1, -1, 0.2));     // heavy loss
    CHECK(!CapacityEstimator::sessionCongested(-1, -1, -1.0));   // nothing known

    CapacityEstimator est(1000000, 40);
    auto r = est.report();
    CHECK(r.capKbps == 700000 && r.maxSessions == 40 && r.usedKbps == 0 && r.measuredUpKbps == 0 && !r.saturated);

    // Three sessions at 10 Mbit/s each for 5 s: 30000 kbps out, nothing suffers
    const std::uint64_t fiveSec30M = 30000ULL * 1000ULL / 8ULL * 5ULL;
    est.tick(5.0, fiveSec30M, std::nullopt, 36000, 3, 0);
    r = est.report();
    CHECK(r.measuredUpKbps == 30000 && r.usedKbps == 36000 && r.sessions == 3 && r.capKbps == 700000 && !r.saturated);
    CHECK(r.nicUpKbps == 0);

    // The window keeps ~10 s: an idle tick halves the average, two more push the busy one out
    est.tick(5.0, 0, std::nullopt, 36000, 3, 0);
    CHECK(est.report().measuredUpKbps == 15000);
    est.tick(5.0, 0, std::nullopt, 36000, 3, 0);
    est.tick(5.0, 0, std::nullopt, 36000, 3, 0);
    CHECK(est.report().measuredUpKbps == 0);

    // One of three suffering (a weak home line) is not a full server line
    est.tick(5.0, fiveSec30M, std::nullopt, 36000, 3, 1);
    CHECK(!est.report().saturated && est.report().capKbps == 700000);
    // Two of three suffering: the line is full at what went out; budget = 0.9 x output x 0.7
    est.tick(5.0, fiveSec30M, std::nullopt, 36000, 3, 2);
    r = est.report();
    CHECK(r.saturated);
    CHECK(est.cleanKbps().has_value() && *est.cleanKbps() == 27000);   // window: 30000 kbps over 10 s
    CHECK(r.capKbps == 18900);
    // Clean again: it grows back 10 % per tick, until the port speed (then no measured limit at all)
    est.tick(5.0, fiveSec30M, std::nullopt, 36000, 3, 0);
    CHECK(!est.report().saturated && *est.cleanKbps() == 29701);
    for (int i = 0; i < 200 && est.cleanKbps(); ++i) est.tick(5.0, fiveSec30M, std::nullopt, 36000, 3, 0);
    CHECK(!est.cleanKbps().has_value() && est.report().capKbps == 700000);

    // The card near the port speed (site, FiveM and sessions together) is a full line too
    CapacityEstimator small(100000, 40);
    const std::uint64_t fiveSec95M = 95000ULL * 1000ULL / 8ULL * 5ULL;
    small.tick(5.0, fiveSec30M, fiveSec95M, 36000, 3, 0);
    r = small.report();
    CHECK(r.nicUpKbps == 95000 && r.saturated);
    CHECK(*small.cleanKbps() == 85500 && r.capKbps == 59850);
    // Too short a tick changes nothing but the counts
    small.tick(0.01, 999999999, std::nullopt, 0, 0, 0);
    CHECK(small.report().usedKbps == 0 && small.report().nicUpKbps == 95000);

    // gecit.ini: uplink_kbps and the session ceiling
    GatewayConfig cfg;
    std::string err;
    CHECK(parseGatewayIniText("uplink_kbps=500000\nen_cok_oturum=120\n", std::filesystem::path(L"C:\\srv\\gecit"), cfg, &err));
    CHECK(cfg.uplinkKbps == 500000 && cfg.maxSessions == 120);
    GatewayConfig defaults;
    CHECK(defaults.uplinkKbps == 1000000 && defaults.maxSessions == 40);
    GatewayConfig bad;
    CHECK(!parseGatewayIniText("uplink_kbps=10\n", std::filesystem::path(L"C:\\srv"), bad, &err));
    CHECK(!parseGatewayIniText("en_cok_oturum=0\n", std::filesystem::path(L"C:\\srv"), bad, &err));
}

// stopSession does not wait for the session's thread: the Qt thread (gw_poll) goes on while a slow PS5 stop runs
void testNonBlockingStop() {
    int argc = 1;
    char name[] = "oviora_gecit_tests";
    char* argv[] = {name, nullptr};
    QCoreApplication app(argc, argv);

    // A tiny Annex-B stream (SPS, PPS, IDR) for the mock source
    const auto h264 = std::filesystem::temp_directory_path() / L"oviora_gecit_test_stop.h264";
    {
        const std::uint8_t bytes[] = {0, 0, 0, 1, 0x67, 0x42, 0xC0, 0x1F, 0x8C, 0x8D, 0x40,
                                      0, 0, 0, 1, 0x68, 0xCE, 0x3C, 0x80,
                                      0, 0, 0, 1, 0x65, 0x88, 0x84, 0x00, 0x33, 0xFF, 0x10, 0x20};
        std::ofstream f(h264, std::ios::binary);
        f.write(reinterpret_cast<const char*>(bytes), sizeof(bytes));
    }

    GatewayConfig cfg;
    cfg.apiUrl = "http://127.0.0.1:9/api.php";   // nothing listens: the client's posts just fail
    cfg.gatewayKey = "test-key-not-secret-0123456789abcdef";
    cfg.stunServers.clear();
    cfg.maxSessions = 40;
    cfg.uplinkKbps = 1000000;
    PhpGatewayClient php(cfg);
    {
        GatewaySessionManager manager(cfg, php, h264);
        GatewaySessionManager::setMockOwnerExitDelayForTest(std::chrono::milliseconds(1500));

        const std::string wsid = "0123456789abcdef0123456789abcdef";
        std::vector<GwJob> jobs(1);
        jobs[0].type = GwJob::Type::Start;
        jobs[0].start.wsid = wsid;
        jobs[0].start.width = 1280;
        jobs[0].start.height = 720;
        jobs[0].start.fps = 60;
        jobs[0].start.bitrateKbps = 10000;
        manager.handleJobs(std::move(jobs));
        CHECK(manager.activeCount() == 1);
        // One stats tick (5 s) with the session open: its reservation is in the capacity report
        const auto tickUntil = std::chrono::steady_clock::now() + std::chrono::milliseconds(5300);
        while (std::chrono::steady_clock::now() < tickUntil) {
            QCoreApplication::processEvents(QEventLoop::AllEvents, 50);
        }
        const auto rep = manager.capacityReport();
        CHECK(rep.usedKbps == 12000 && rep.sessions == 1 && rep.capKbps == 700000 && rep.maxSessions == 40);

        std::vector<GwJob> stop(1);
        stop[0].type = GwJob::Type::Stop;
        stop[0].stop.wsid = wsid;
        stop[0].stop.reason = "user";
        const auto t0 = std::chrono::steady_clock::now();
        manager.handleJobs(std::move(stop));
        const auto ms = std::chrono::duration_cast<std::chrono::milliseconds>(std::chrono::steady_clock::now() - t0).count();
        std::cout << "  stop returned in " << ms << " ms (session thread lingers 1500 ms)\n";
        CHECK(ms < 500);
        CHECK(manager.activeCount() == 0);
        CHECK(manager.pendingStops() == 1);

        // Meanwhile the Qt thread still runs its timers
        bool ticked = false;
        QTimer::singleShot(10, &app, [&ticked]() { ticked = true; });
        const auto until = std::chrono::steady_clock::now() + std::chrono::milliseconds(300);
        while (!ticked && std::chrono::steady_clock::now() < until) {
            QCoreApplication::processEvents(QEventLoop::AllEvents, 20);
        }
        CHECK(ticked);

        // The thread is collected in the background
        const auto deadline = std::chrono::steady_clock::now() + std::chrono::seconds(5);
        while (manager.pendingStops() > 0 && std::chrono::steady_clock::now() < deadline) {
            std::this_thread::sleep_for(std::chrono::milliseconds(20));
        }
        CHECK(manager.pendingStops() == 0);

        // A second session, then shutdown: waits (bounded) for its thread
        std::vector<GwJob> again(1);
        again[0].type = GwJob::Type::Start;
        again[0].start.wsid = "fedcba9876543210fedcba9876543210";
        again[0].start.bitrateKbps = 15000;
        manager.handleJobs(std::move(again));
        CHECK(manager.activeCount() == 1);
        GatewaySessionManager::setMockOwnerExitDelayForTest(std::chrono::milliseconds(300));
        CHECK(manager.shutdownAll(std::chrono::seconds(5)));
        CHECK(manager.activeCount() == 0 && manager.pendingStops() == 0);
        GatewaySessionManager::setMockOwnerExitDelayForTest(std::chrono::milliseconds(0));
    }
    std::error_code ec;
    std::filesystem::remove(h264, ec);
}

// The manager's capacity report: reservations of open sessions, the configured ceiling and budget
void testManagerCapacityReport() {
    int argc = 1;
    char name[] = "oviora_gecit_tests";
    char* argv[] = {name, nullptr};
    QCoreApplication app(argc, argv);
    GatewayConfig cfg;
    cfg.apiUrl = "http://127.0.0.1:9/api.php";
    cfg.gatewayKey = "test-key-not-secret-0123456789abcdef";
    cfg.stunServers.clear();
    cfg.maxSessions = 33;
    cfg.uplinkKbps = 200000;
    PhpGatewayClient php(cfg);
    GatewaySessionManager manager(cfg, php, std::filesystem::path(L"C:\\yok\\yok.h264"));
    const auto r = manager.capacityReport();
    CHECK(r.capKbps == 140000 && r.maxSessions == 33 && r.usedKbps == 0 && r.sessions == 0);
    // A signal / stop for a wsid the gateway does not have is dropped
    std::vector<GwJob> orphans(2);
    orphans[0].type = GwJob::Type::Signal;
    orphans[0].signal.wsid = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    orphans[0].signal.data = {{"type", "offer"}, {"sdp", "v=0"}};
    orphans[1].stop.wsid = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    manager.handleJobs(std::move(orphans));
    CHECK(manager.activeCount() == 0);
    CHECK(manager.shutdownAll(std::chrono::seconds(2)));
}

// Several gateways (sozlesme 3 H): gecit.ini dugum / genel_adres / https api, and the headers every request carries
void testNodeConfigAndHeaders() {
    std::string err;
    {
        GatewayConfig cfg;
        CHECK(parseGatewayIniText("api=https://oviora.tr/api.php\ndugum=ist-2\ngenel_adres=203.0.113.7\n",
                                  std::filesystem::path(L"C:\\srv\\gecit"), cfg, &err));
        CHECK(cfg.nodeName == "ist-2" && cfg.publicAddress == "203.0.113.7" && cfg.apiUsesTls());
    }
    {
        GatewayConfig cfg;
        CHECK(parseGatewayIniText("api=http://127.0.0.1:8090/api.php\n", std::filesystem::path(L"C:\\srv"), cfg, &err));
        CHECK(cfg.nodeName == "ana" && cfg.publicAddress.empty() && !cfg.apiUsesTls());
    }
    for (const char* bad : {"dugum=Ist-2\n", "dugum=../x\n", "dugum=-a\n", "dugum=a_b\n", "dugum=\n",
                            "dugum=abcdefghijabcdefghijabcdefghijabc\n", "genel_adres=300.1.1.1\n", "genel_adres=1.2.3\n",
                            "genel_adres=example.org\n", "genel_adres=01.2.3.4\n", "api=ftp://x/api.php\n"}) {
        GatewayConfig cfg;
        CHECK(!parseGatewayIniText(bad, std::filesystem::path(L"C:\\srv"), cfg, &err));
    }
    CHECK(isValidNodeName("a") && isValidNodeName("ana") && isValidNodeName("abcdefghijabcdefghijabcdefghijab"));
    CHECK(isValidIpAddress("2001:db8::1") && isValidIpAddress("::ffff:192.0.2.1") && !isValidIpAddress("2001::db8::1"));
    {
        GatewayConfig cfg;
        CHECK(parseGatewayIniText("genel_adres=2001:db8::7\n", std::filesystem::path(L"C:\\srv"), cfg, &err));
        CHECK(cfg.publicAddress == "2001:db8::7");
    }

    const auto h = PhpGatewayClient::requestHeaders(QByteArrayLiteral("k"), QByteArrayLiteral("ist-2"));
    bool key = false, node = false;
    for (const auto& [n, v] : h) {
        key = key || (n == "X-Oviora-Gecit" && v == "k");
        node = node || (n == "X-Oviora-Dugum" && v == "ist-2");
    }
    CHECK(key && node);

    // A real request to a local listener: the node's name, its key and its public address arrive
    int argc = 1;
    char name[] = "oviora_gecit_tests";
    char* argv[] = {name, nullptr};
    QCoreApplication app(argc, argv);
    QTcpServer server;
    CHECK(server.listen(QHostAddress::LocalHost, 0));
    QByteArray seen;
    QObject::connect(&server, &QTcpServer::newConnection, &server, [&server, &seen]() {
        QTcpSocket* s = server.nextPendingConnection();
        QObject::connect(s, &QTcpSocket::readyRead, s, [s, &seen]() {
            seen += s->readAll();
            const auto end = seen.indexOf("\r\n\r\n");
            if (end >= 0 && seen.size() >= end + 4 && seen.indexOf("}", end) > 0) {
                s->write("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"ok\":true}");
                s->disconnectFromHost();
            }
        });
    });
    GatewayConfig cfg;
    cfg.apiUrl = std::format("http://127.0.0.1:{}/api.php", server.serverPort());
    cfg.gatewayKey = "dugum-test-anahtari-0123456789abcdef";
    cfg.nodeName = "ist-2";
    cfg.publicAddress = "203.0.113.7";
    {
        PhpGatewayClient php(cfg);
        CapacityReport rep;
        rep.capKbps = 70000;
        rep.maxSessions = 40;
        php.sendCapacity(rep);
        const auto until = std::chrono::steady_clock::now() + std::chrono::seconds(5);
        while (!seen.contains("\"addr\"") && std::chrono::steady_clock::now() < until) {
            QCoreApplication::processEvents(QEventLoop::AllEvents, 20);
        }
        for (int i = 0; i < 10; ++i) QCoreApplication::processEvents(QEventLoop::AllEvents, 10);
    }
    // Qt 6 sends header names in lower case (HTTP names are case-insensitive; PHP reads HTTP_X_OVIORA_*)
    const std::string req = seen.toLower().toStdString();
    CHECK(req.find("x-oviora-dugum: ist-2\r\n") != std::string::npos);
    CHECK(req.find("x-oviora-gecit: dugum-test-anahtari-0123456789abcdef\r\n") != std::string::npos);
    CHECK(req.find("\"addr\":\"203.0.113.7\"") != std::string::npos);
    CHECK(req.find("\"a\":\"gw_capacity\"") != std::string::npos);

    // HTTPS for a remote node: Qt's TLS plugin (tls\qschannelbackend.dll) must load
    CHECK(QSslSocket::supportsSsl());
    std::cout << "  TLS backend: " << QSslSocket::activeBackend().toStdString() << "\n";
}

} // namespace

// The play page's connecting steps: the backend's stage mapped to gw_state stage, the request body, and the mock source
// reporting all four steps in order (to a fake PHP)
void testConnectStages() {
    using oviora::remoteplay::ConnectStage;
    CHECK(webConnectStage(int(ConnectStage::Idle)).empty());
    CHECK(webConnectStage(int(ConnectStage::PsnReach)) == "psn");
    CHECK(webConnectStage(int(ConnectStage::PsnPunch)) == "uyandir");
    CHECK(webConnectStage(int(ConnectStage::Opening)) == "baglanti");
    CHECK(webConnectStage(int(ConnectStage::PsnData)) == "baglanti");
    CHECK(webConnectStage(int(ConnectStage::Connected)) == "goruntu");
    CHECK(webConnectStage(99).empty() && webConnectStage(-1).empty());
    const auto withStage = nlohmann::json::parse(PhpGatewayClient::stateBody("abc", "baglaniyor", "", "uyandir"));
    CHECK(withStage["a"] == "gw_state" && withStage["wsid"] == "abc" && withStage["state"] == "baglaniyor"
          && withStage["error"] == "" && withStage["stage"] == "uyandir");
    const auto plain = nlohmann::json::parse(PhpGatewayClient::stateBody("abc", "hata", "PS5 akışı sonlandırdı."));
    CHECK(!plain.contains("stage") && plain["error"] == "PS5 akışı sonlandırdı.");

    int argc = 1;
    char name[] = "oviora_gecit_tests";
    char* argv[] = {name, nullptr};
    QCoreApplication app(argc, argv);
    QTcpServer server;
    CHECK(server.listen(QHostAddress::LocalHost, 0));
    QByteArray seen;
    QObject::connect(&server, &QTcpServer::newConnection, &server, [&server, &seen]() {
        QTcpSocket* s = server.nextPendingConnection();
        auto buf = std::make_shared<QByteArray>();
        QObject::connect(s, &QTcpSocket::readyRead, s, [s, buf, &seen]() {
            *buf += s->readAll();
            const auto end = buf->indexOf("\r\n\r\n");
            if (end >= 0 && buf->indexOf("}", end) > 0) {
                seen += buf->mid(end + 4) + "\n";
                buf->clear();
                s->write("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"ok\":true}");
                s->disconnectFromHost();
            }
        });
    });
    const auto h264 = std::filesystem::temp_directory_path() / L"oviora_gecit_test_stage.h264";
    {
        const std::uint8_t bytes[] = {0, 0, 0, 1, 0x67, 0x42, 0xC0, 0x1F, 0x8C, 0x8D, 0x40,
                                      0, 0, 0, 1, 0x68, 0xCE, 0x3C, 0x80,
                                      0, 0, 0, 1, 0x65, 0x88, 0x84, 0x00, 0x33, 0xFF, 0x10, 0x20};
        std::ofstream f(h264, std::ios::binary);
        f.write(reinterpret_cast<const char*>(bytes), sizeof(bytes));
    }
    GatewayConfig cfg;
    cfg.apiUrl = std::format("http://127.0.0.1:{}/api.php", server.serverPort());
    cfg.gatewayKey = "test-key-not-secret-0123456789abcdef";
    cfg.stunServers.clear();
    cfg.maxSessions = 40;
    cfg.uplinkKbps = 1000000;
    {
        PhpGatewayClient php(cfg);
        GatewaySessionManager manager(cfg, php, h264);
        std::vector<GwJob> jobs(1);
        jobs[0].type = GwJob::Type::Start;
        jobs[0].start.wsid = "00112233445566778899aabbccddeeff";
        jobs[0].start.bitrateKbps = 6000;
        manager.handleJobs(std::move(jobs));
        const auto until = std::chrono::steady_clock::now() + std::chrono::seconds(5);
        while (!seen.contains("\"stage\":\"goruntu\"") && std::chrono::steady_clock::now() < until) {
            QCoreApplication::processEvents(QEventLoop::AllEvents, 20);
        }
        CHECK(manager.shutdownAll(std::chrono::seconds(5)));
        for (int i = 0; i < 10; ++i) QCoreApplication::processEvents(QEventLoop::AllEvents, 10);
    }
    std::vector<std::string> stages;
    for (const auto& line : seen.split('\n')) {
        if (line.trimmed().isEmpty()) continue;
        const auto j = nlohmann::json::parse(line.toStdString(), nullptr, false);
        if (j.is_object() && j.value("a", "") == "gw_state" && j.contains("stage")) {
            CHECK(j.value("state", "") == "baglaniyor" && j.value("wsid", "") == "00112233445566778899aabbccddeeff");
            stages.push_back(j.value("stage", ""));
        }
    }
    std::sort(stages.begin(), stages.end());
    std::cout << "  mock stages reported: " << stages.size() << "\n";
    CHECK((stages == std::vector<std::string>{"baglanti", "goruntu", "psn", "uyandir"}));
    std::error_code ec;
    std::filesystem::remove(h264, ec);
}

int main() {
    testKumandaBinaryParsing();
    testH264RelayCache();
    testContractJsonAndIni();
    testSpsAndProfileSelection();
    testRtcpFeedbackParsing();
    testKontrolV2AndQualityLadder();
    testSessionLifecycle();
    testHevcPassthrough();
    testRemovedIzletInputsIgnored();
    testRtpPacketizerRoundTrip();
    testCapacityEstimator();
    testNonBlockingStop();
    testManagerCapacityReport();
    testNodeConfigAndHeaders();
    testConnectStages();
    std::cout << "oviora-gecit unit tests PASSED\n";
    return 0;
}
