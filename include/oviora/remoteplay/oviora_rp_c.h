/* SPDX-License-Identifier: GPL-3.0-only */
/*
 * Thin C ABI over oviora::remoteplay::ChiakiBackend for the Rust web gateway (crates/oviora-gecit, ps5_source.rs).
 * It exposes exactly what the C++ gateway (apps/oviora-gecit/GatewaySessionManager.cpp, runRealPs5Owner) uses: a PSN
 * session in media relay mode (raw Annex-B video and Opus packets, no decoder), IDR requests, the browser's loss for
 * the console's encoder, controller input, rumble, the PS5 leg's loss and the connecting steps.
 *
 * Threading
 * - ChiakiBackend must be driven from one owner thread. oviora_rp_start() starts that thread inside this library; it
 *   runs backend.start() (PSN hole punching, may block for many seconds), then the same 4 ms control loop the C++
 *   gateway ran, and finally backend.stop().
 * - oviora_rp_request_idr / oviora_rp_set_downstream_loss / oviora_rp_submit_controller only store the request; the
 *   owner thread applies it. They are thread-safe and never block on the PS5.
 * - Callbacks come from library threads: on_video from the PS5 video thread, on_audio from its audio thread, on_stage
 *   from the owner thread or the PS5 event thread, on_rumble / on_ps5_loss / on_error / on_closed from the owner thread.
 *   They must be quick, must not throw/unwind and must NEVER call oviora_rp_stop() or oviora_rp_destroy() (that joins
 *   the calling thread). Byte pointers are valid during the callback only.
 * - oviora_rp_stop() blocks until the owner thread has stopped and joined the PS5 session (it may wait for a start
 *   still punching). After it returns no callback runs again.
 * - No C++ exception crosses this boundary: every entry point catches and reports an error code instead.
 */
#ifndef OVIORA_REMOTEPLAY_OVIORA_RP_C_H
#define OVIORA_REMOTEPLAY_OVIORA_RP_C_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct OvioraRpSession OvioraRpSession;

/* Return codes */
#define OVIORA_RP_OK 0
#define OVIORA_RP_ERR_INVALID_ARG (-1)
#define OVIORA_RP_ERR_STATE (-2)          /* started twice, or not started */
#define OVIORA_RP_ERR_NOT_CONNECTED (-3)  /* the PS5 stream is not up yet */
#define OVIORA_RP_ERR_INTERNAL (-4)       /* allocation/thread failure or a caught exception */

/* Codec (H.264 or H.265 SDR; the web gateway never asks for HDR) */
#define OVIORA_RP_CODEC_H264 0
#define OVIORA_RP_CODEC_H265 1

/* Video sample kind */
#define OVIORA_RP_SAMPLE_CODEC_CONFIG 0
#define OVIORA_RP_SAMPLE_ACCESS_UNIT 1

/* Connecting steps (= oviora::remoteplay::ConnectStage; Idle is never reported) */
#define OVIORA_RP_STAGE_IDLE 0
#define OVIORA_RP_STAGE_PSN_REACH 1
#define OVIORA_RP_STAGE_PSN_PUNCH 2
#define OVIORA_RP_STAGE_OPENING 3
#define OVIORA_RP_STAGE_PSN_DATA 4
#define OVIORA_RP_STAGE_CONNECTED 5

/* One PSN session start. Strings are NUL-terminated UTF-8 and copied by oviora_rp_start(); the caller may wipe its
   copy of the token as soon as the call returns (the library wipes its own once the PS5 library has consumed it). */
typedef struct OvioraRpConfig {
    uint32_t struct_size;            /* sizeof(OvioraRpConfig) */
    const char* psn_duid_hex;        /* console id, hex */
    const char* psn_token;           /* PSN access token (secret) */
    const char* psn_account_id_b64;  /* PSN account id, base64 of 8 bytes */
    uint32_t width, height, fps;     /* already snapped to a PS5 preset (1080/720/540/360, 30/60) */
    uint32_t bitrate_kbps;           /* clamped to 1000..100000 */
    int32_t codec;                   /* OVIORA_RP_CODEC_* */
} OvioraRpConfig;

typedef struct OvioraRpTouch {
    int8_t id;  /* -1: no contact */
    uint8_t reserved;
    uint16_t x, y;
} OvioraRpTouch;

/* The browser's pad (DataChannel "kumanda"); buttons use oviora::remoteplay::ControllerState::Button bits. */
typedef struct OvioraRpController {
    uint32_t buttons;
    int16_t left_x, left_y, right_x, right_y;
    uint8_t l2, r2;
    uint8_t input_active;
    uint8_t reserved;
    OvioraRpTouch touches[2];
} OvioraRpController;

typedef struct OvioraRpCallbacks {
    uint32_t struct_size; /* sizeof(OvioraRpCallbacks) */
    void* user;
    /* Annex-B codec configuration or access unit. lost_or_recovered: frames were lost before it or a reference was
       recovered (the relay then waits for / asks for an IDR). */
    void (*on_video)(void* user, const uint8_t* data, size_t size, int32_t kind, int32_t codec, uint32_t width,
                     uint32_t height, uint8_t is_idr, uint8_t lost_or_recovered);
    /* One raw Opus packet (size 0 on packet loss concealment). */
    void (*on_audio)(void* user, const uint8_t* data, size_t size, uint32_t channels, uint32_t rate,
                     uint32_t frame_size);
    void (*on_stage)(void* user, int32_t stage);
    void (*on_rumble)(void* user, uint8_t left, uint8_t right);
    /* The PS5 leg's packet loss share 0..1 (its congestion control's window), when it changes, at most 10 per s. */
    void (*on_ps5_loss)(void* user, double loss);
    /* The session failed (start failure, or the PS5 ended it abnormally). message: user-facing Turkish text.
       code: the start failure code, or the PS5 quit reason. Always followed by on_closed(user, 0). */
    void (*on_error)(void* user, int32_t code, const char* message_utf8);
    /* The session ended on its own (not through oviora_rp_stop); normal_end = 1 when the PS5 closed the stream
       normally. Sent at once, before the PS5 session is torn down (like the C++ gateway), so media callbacks of the
       ending stream may still arrive until oviora_rp_stop() returns; that must still be called (from another
       thread). */
    void (*on_closed)(void* user, int32_t normal_end);
} OvioraRpCallbacks;

/* Once per process, before the first start: initializes the PS5 library and sends this library's log lines to
   log_path_utf8 (NULL: console only). console_enabled: also write them to stdout. */
int32_t oviora_rp_global_init(const char* log_path_utf8, int32_t console_enabled);

/* NULL on failure. The callbacks (and user) must stay valid until oviora_rp_destroy() returns. */
OvioraRpSession* oviora_rp_create(const OvioraRpCallbacks* callbacks);
/* Starts the owner thread and returns at once; failures after this point arrive as on_error + on_closed. */
int32_t oviora_rp_start(OvioraRpSession* session, const OvioraRpConfig* config);
/* Blocks until the PS5 session is stopped and joined. Idempotent. Never from a callback. */
void oviora_rp_stop(OvioraRpSession* session);
/* oviora_rp_stop() and free. NULL is ignored. A session runs once: a new start needs a new session. */
void oviora_rp_destroy(OvioraRpSession* session);

/* Asks the console for an IDR (sent by the owner thread, at most one per 500 ms).
   OVIORA_RP_ERR_NOT_CONNECTED while the stream is not up: the caller keeps the request and asks again later. */
int32_t oviora_rp_request_idr(OvioraRpSession* session);
/* The browser line's loss 0..1, reported to the console with its own (applied by the owner thread). */
int32_t oviora_rp_set_downstream_loss(OvioraRpSession* session, double share);
/* The pad state to send; the owner thread sends the latest one every 4 ms. */
int32_t oviora_rp_submit_controller(OvioraRpSession* session, const OvioraRpController* state);

#ifdef __cplusplus
}
#endif

#endif /* OVIORA_REMOTEPLAY_OVIORA_RP_C_H */
