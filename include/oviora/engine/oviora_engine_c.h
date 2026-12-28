/*
 * oviora_engine_c.h - the video engine's C ABI for a host outside C++ (the Rust application with the Slint
 * interface and its own PS5 session). Built as the static library oviora_engine_c (CMake option
 * OVIORA_ENGINE_C_ABI). Everything behind this header stays C++: decode, the enhancement graph (NR/SR/FG/colour),
 * pacing, D3D12 presentation, audio output, subtitle/backdrop region copies, poster frames and screenshots.
 *
 * Design: rust-motor-sinir.md (E:\claude\Project-Oviora\07-belgeler\planlar-raporlar). Summary of the rules:
 *
 * Ownership
 * - OvioraEngine is opaque. oviora_engine_create() returns it, oviora_engine_destroy() frees it; nothing else.
 * - The engine creates and owns ONE child window inside the host's parent HWND and presents into it with its own
 *   flip-model swapchain. The host positions it (oviora_engine_set_bounds) and may read its HWND
 *   (oviora_engine_video_hwnd) to add overlay windows or a window region, but must never destroy or repaint it.
 * - Strings in are NUL-terminated UTF-8, copied before the call returns. Pointers handed to callbacks (strings,
 *   pixels, structs) are valid during the callback only. Buffers the host passes for output are written up to
 *   `capacity`; `needed` (when not NULL) receives the full size including the terminating NUL.
 *
 * Threading
 * - create / destroy / set_bounds / set_visible / video_hwnd: on the thread that owns the parent HWND (the host's
 *   UI thread) - they create, move or destroy a window.
 * - Every other function: any thread, never blocks on the GPU or the network (commands are queued to the engine's
 *   owner thread). The stream push functions are meant for the host's PS5 receive threads.
 * - Callbacks come from engine threads: on_state / on_stats / on_frame_saved / on_poster / on_subtitle_sample /
 *   on_backdrop_sample from one notifier thread, on_stream_idr_request from the stream decoder thread. They must be
 *   quick, must not unwind (no Rust panic across them), may call any function of this header EXCEPT
 *   oviora_engine_destroy(). Marshal to the UI thread yourself.
 * - After oviora_engine_destroy() returns no callback runs again.
 *
 * Errors
 * - No C++ exception crosses this boundary: every entry point catches and returns OVIORA_ENGINE_E_INTERNAL.
 * - Engine status texts (state callback, snapshot JSON) are the engine's own source strings; the host translates
 *   them with i18n/catalog.json exactly as the QML interface does.
 */
#ifndef OVIORA_ENGINE_OVIORA_ENGINE_C_H
#define OVIORA_ENGINE_OVIORA_ENGINE_C_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/* Bumped on any incompatible change; structs also carry struct_size so fields can be appended compatibly. */
#define OVIORA_ENGINE_ABI_VERSION 1u

/* Return codes */
#define OVIORA_ENGINE_OK 0
#define OVIORA_ENGINE_E_INVALID_ARG (-1)
#define OVIORA_ENGINE_E_STATE (-2)            /* wrong state for the call (e.g. stream push without an open stream) */
#define OVIORA_ENGINE_E_NOT_READY (-3)        /* stream opened but the decoder is not attached yet: retry/keep IDR */
#define OVIORA_ENGINE_E_UNSUPPORTED (-4)      /* not built in (e.g. stream input without OVIORA_ENABLE_REMOTEPLAY) */
#define OVIORA_ENGINE_E_REJECTED (-5)         /* the engine refused the request (bad sample, invalid settings) */
#define OVIORA_ENGINE_E_BUFFER_TOO_SMALL (-6) /* output truncated; *needed has the full size */
#define OVIORA_ENGINE_E_INTERNAL (-7)         /* allocation failure or a caught exception */

/* Transport state (= oviora::engine::TransportState) */
#define OVIORA_ENGINE_TRANSPORT_EMPTY 0
#define OVIORA_ENGINE_TRANSPORT_OPENING 1
#define OVIORA_ENGINE_TRANSPORT_PLAYING 2
#define OVIORA_ENGINE_TRANSPORT_PAUSED 3
#define OVIORA_ENGINE_TRANSPORT_ENDED 4
#define OVIORA_ENGINE_TRANSPORT_STOPPING 5
#define OVIORA_ENGINE_TRANSPORT_FAILED 6

/* Stream codecs (= oviora::remoteplay::Codec) */
#define OVIORA_ENGINE_CODEC_H264 0
#define OVIORA_ENGINE_CODEC_H265 1
#define OVIORA_ENGINE_CODEC_H265_HDR 2

/* Stream sample kinds */
#define OVIORA_ENGINE_SAMPLE_CODEC_CONFIG 0 /* SPS/PPS(/VPS) only */
#define OVIORA_ENGINE_SAMPLE_ACCESS_UNIT 1  /* one complete picture (may carry its parameter sets too) */

/* oviora_engine_stream_push_video flags */
#define OVIORA_ENGINE_VIDEO_REFERENCE_RECOVERED 0x1u /* a lost reference was recovered (not a keyframe hint) */
#define OVIORA_ENGINE_VIDEO_WIRE_INDEX_VALID 0x2u    /* wire_frame_index carries the console's frame index */
/* oviora_engine_stream_push_audio flags */
#define OVIORA_ENGINE_AUDIO_DISCONTINUITY 0x1u

/* Stream decode preference */
#define OVIORA_ENGINE_DECODE_AUTO 0
#define OVIORA_ENGINE_DECODE_SOFTWARE 1
#define OVIORA_ENGINE_DECODE_HARDWARE 2

/* Window hints for the presenter (the QML front end sets the same window properties) */
#define OVIORA_ENGINE_HINT_INTERACTIVE_MOVE 0    /* value 1 while the user drags/sizes the top-level window */
#define OVIORA_ENGINE_HINT_DPI_TRANSITION 1      /* value 1 while a DPI change re-lays out the window */
#define OVIORA_ENGINE_HINT_RESIZE_DEFER_UNTIL 2  /* GetTickCount64() value until which resizes are deferred, 0 off */
#define OVIORA_ENGINE_HINT_FILM_PIXEL_ROUNDING 3 /* film-fitted window rounding allowance in 1/1024 px, 0 off */

/* oviora_engine_settings_get_json `which` */
#define OVIORA_ENGINE_SETTINGS_PENDING 0 /* what the host last asked for (shown by the UI) */
#define OVIORA_ENGINE_SETTINGS_DESIRED 1 /* what the engine accepted */
#define OVIORA_ENGINE_SETTINGS_APPLIED 2 /* what the running graph uses */

/* Preset contents mask (= oviora::engine::PresetContent) */
#define OVIORA_ENGINE_PRESET_CHAIN 0x1u
#define OVIORA_ENGINE_PRESET_COLOR 0x2u
#define OVIORA_ENGINE_PRESET_FRAME_GENERATION 0x4u
#define OVIORA_ENGINE_PRESET_AUDIO 0x8u
#define OVIORA_ENGINE_PRESET_FLOW 0x10u

typedef struct OvioraEngine OvioraEngine;

/* Numbers for a statistics overlay and the stream info panel. All counters are cumulative for the session. */
typedef struct OvioraEngineStats {
    uint32_t struct_size;
    int32_t transport;               /* OVIORA_ENGINE_TRANSPORT_* */
    uint64_t session_id;             /* grows with every open */
    uint8_t running, failed, gpu_failed, image, remote_play, applying, audio_available, muted;
    uint8_t nr_active, sr_active, fg_active, video_hdr_active, source_hdr, remote_link_ready, remote_recovering, reserved0;
    float volume;
    uint32_t source_width, source_height;  /* coded size */
    double source_display_aspect;          /* 0 = use coded size */
    uint32_t output_width, output_height;  /* after SR */
    double position_s, duration_s;         /* duration 0 for live sources */
    double source_fps;                     /* completed source frames per second */
    double present_fps;                    /* presents per second (incl. generated); 0 = unknown */
    double present_low1_fps;               /* 1% low of the presents; 0 = unknown */
    double nominal_source_fps;
    double late_ms, late_p95_ms;
    uint64_t frames, generated;
    uint64_t vram_usage_mib, vram_budget_mib;
    /* PS5 stream (remote_play) */
    int32_t remote_state;                  /* oviora::remoteplay::SessionState */
    uint32_t remote_reconnect_attempts;
    double remote_received_fps, remote_decoded_fps;
    uint64_t remote_received, remote_decoded, remote_dropped, remote_skipped;
    double remote_packet_loss, remote_mbps, remote_rtt_ms; /* as the host reported them for an external stream */
    double decode_mean_ms, decode_p95_ms;  /* -1 = unknown */
    uint8_t remote_hardware_decode;
    uint8_t reserved1[3];
    /* Display */
    uint32_t display_vrr;                  /* 0 unknown, 1 no VRR, 2 capable not possible now, 3 possible, 4 active */
    double display_refresh_hz;
    uint32_t fg_multi_frame_max;           /* DLSSG generated frames ceiling, 0 = unknown */
    uint32_t display_fg_suggestion;        /* 0 fits, 1 suggest FG off, else suggested multiplier */
} OvioraEngineStats;

/* A CPU copy of a region of the processed frame (subtitle translation / menu backdrop). */
typedef struct OvioraEngineRegionSample {
    uint64_t serial;
    uint32_t frame_width, frame_height;    /* the whole processed frame */
    uint32_t x, y, width, height;          /* the region inside it, pixels */
    uint32_t dxgi_format;                  /* DXGI_FORMAT of the pixels (R8G8B8A8/B8G8R8A8/R10G10B10A2/R16G16B16A16_FLOAT) */
    uint32_t bytes_per_pixel;
    int64_t captured_ms;                   /* wall clock, ms since 1970 */
    const uint8_t* pixels;                 /* tight rows: width * bytes_per_pixel each */
    size_t size;
} OvioraEngineRegionSample;

typedef struct OvioraEngineCallbacks {
    uint32_t struct_size; /* sizeof(OvioraEngineCallbacks) */
    void* user;
    /* Transport/status change (also once per open). status_utf8: the engine's status text. */
    void (*on_state)(void* user, uint64_t session_id, int32_t transport, int32_t failed, const char* status_utf8);
    /* Every stats interval while a source is open, and once when it closes. */
    void (*on_stats)(void* user, const OvioraEngineStats* stats);
    /* oviora_engine_save_frame finished; path is the file actually written (HDR may become .jxr). */
    void (*on_frame_saved)(void* user, const char* path_utf8);
    /* A new poster frame (small RGBA8) for the minimal bar; width = 0 when the source has none. */
    void (*on_poster)(void* user, uint64_t session_id, const uint8_t* rgba, uint32_t width, uint32_t height);
    void (*on_subtitle_sample)(void* user, const OvioraEngineRegionSample* sample);
    void (*on_backdrop_sample)(void* user, const OvioraEngineRegionSample* sample);
    /* External stream: the decoder needs a keyframe; ask the console for an IDR (decoder thread). */
    void (*on_stream_idr_request)(void* user);
} OvioraEngineCallbacks;

typedef struct OvioraEngineGlobalInit {
    uint32_t struct_size;            /* sizeof(OvioraEngineGlobalInit) */
    const char* log_path_utf8;       /* engine log file (appended, rotated at 16/64 MB); NULL: no file */
    int32_t console_log;             /* also write log lines to stdout */
    const char* crash_dump_dir_utf8; /* where the hang watchdog writes dumps; NULL: the log's folder */
} OvioraEngineGlobalInit;

typedef struct OvioraEngineCreateInfo {
    uint32_t struct_size;            /* sizeof(OvioraEngineCreateInfo) */
    void* parent_hwnd;               /* HWND of the host window the video child lives in */
    int32_t x, y, width, height;     /* initial child rectangle in the parent's client pixels */
    const char* data_dir_utf8;       /* presets.v1 / chain-session.v1 folder (the app's user-data folder);
                                        NULL: <app root>\runtime_local */
    uint32_t stats_interval_ms;      /* on_stats period; 0 = 250, clamped to 16..5000 */
    OvioraEngineCallbacks callbacks;
} OvioraEngineCreateInfo;

/* A PS5 stream whose protocol session runs in the host. The engine validates the profile like the built-in
   session: 960x540 / 1280x720 / 1920x1080, 30 or 60 fps, 1000..100000 kbit/s. */
typedef struct OvioraEngineStreamDesc {
    uint32_t struct_size;            /* sizeof(OvioraEngineStreamDesc) */
    int32_t codec;                   /* OVIORA_ENGINE_CODEC_* */
    uint32_t width, height, fps, bitrate_kbps;
    int32_t decode;                  /* OVIORA_ENGINE_DECODE_* */
    uint8_t smoothing;               /* even out arrival jitter by a frame or two (internet streams) */
    uint8_t high_quality_sampling;   /* chroma reconstruction; 1 = the app default */
    uint8_t reserved[2];
} OvioraEngineStreamDesc;

typedef struct OvioraEngineLink {
    uint32_t struct_size;
    uint8_t ready, microphone_on, reserved[2];
    double packet_loss;              /* 0..1 */
    double measured_mbps;
    double rtt_ms;                   /* -1 unknown */
} OvioraEngineLink;

/* View transform of the picture inside the video window (= oviora::engine::PreviewView). */
typedef struct OvioraEngineView {
    uint32_t struct_size;
    float zoom;                      /* 0.05..64 */
    float center_x, center_y;        /* 0..1 of the oriented picture */
    int32_t mode;                    /* 0 fit, 1 native pixels, 2 fill, 3 stretch, 4 16:9, 5 4:3, 6 21:9 */
    double display_aspect;           /* 0 keep the source's */
} OvioraEngineView;

/* ---- process ------------------------------------------------------------------------------------------------ */
uint32_t oviora_engine_abi_version(void);
/* Once per process before the first create. Safe to call again (later calls only change the log file). */
int32_t oviora_engine_global_init(const OvioraEngineGlobalInit* init);
/* The engine starts helper processes of the host executable (AMD HIP self-test, FG compatibility probe). Call this
   first thing in main(): returns -1 when this process is a normal start, otherwise the exit code to return. */
int32_t oviora_engine_child_main(void);

/* ---- lifetime and window (host UI thread) ----------------------------------------------------------------- */
OvioraEngine* oviora_engine_create(const OvioraEngineCreateInfo* info); /* NULL on failure */
void oviora_engine_destroy(OvioraEngine* engine);                       /* NULL ignored; bounded wait for the GPU */
void* oviora_engine_video_hwnd(OvioraEngine* engine);
int32_t oviora_engine_set_bounds(OvioraEngine* engine, int32_t x, int32_t y, int32_t width, int32_t height);
int32_t oviora_engine_set_visible(OvioraEngine* engine, int32_t visible);

/* ---- presentation ------------------------------------------------------------------------------------------ */
/* The host makes its window fullscreen; this tells the presenter (pacing, memory protection). */
int32_t oviora_engine_set_fullscreen(OvioraEngine* engine, int32_t fullscreen);
int32_t oviora_engine_set_window_hint(OvioraEngine* engine, int32_t hint, uint64_t value);
int32_t oviora_engine_set_fullscreen_memory_protection(OvioraEngine* engine, int32_t enabled);
/* JSON object, keys: low_queue, display_sync (0 tearing, 1 vsync, 2 auto), output_rate (0 off, 1 follow display,
   2 custom), custom_fps, hdr_fg_compatibility, variable_refresh, nvidia_low_latency (0/1). Patch = only given keys. */
int32_t oviora_engine_presentation_patch_json(OvioraEngine* engine, const char* json_utf8);
int32_t oviora_engine_presentation_get_json(OvioraEngine* engine, char* buffer, size_t capacity, size_t* needed);

/* ---- sources ----------------------------------------------------------------------------------------------- */
/* Video file, PNG/JPEG image or network URL; replaces the current source. Progress arrives through on_state. */
int32_t oviora_engine_open_file(OvioraEngine* engine, const char* path_utf8);
/* Opens an external PS5 stream; then push media with the stream_* functions until close/another open. */
int32_t oviora_engine_open_stream(OvioraEngine* engine, const OvioraEngineStreamDesc* desc);
/* Stops whatever is open (asynchronous; on_state reports EMPTY). */
int32_t oviora_engine_close(OvioraEngine* engine);

int32_t oviora_engine_stream_push_video(OvioraEngine* engine, const uint8_t* data, size_t size, int32_t kind,
                                        uint32_t width, uint32_t height, int32_t frames_lost, uint32_t flags,
                                        uint16_t wire_frame_index);
/* Interleaved 16-bit PCM, 48 kHz, 1 or 2 channels; `frames` per channel (at most 200 ms per call). */
int32_t oviora_engine_stream_push_audio(OvioraEngine* engine, const int16_t* pcm, size_t frames, uint32_t channels,
                                        uint32_t rate, uint32_t flags);
int32_t oviora_engine_stream_connected(OvioraEngine* engine);
/* The host's session ended or failed: the engine stops the stream and reports FAILED with this code. */
int32_t oviora_engine_stream_failed(OvioraEngine* engine, int32_t code);
int32_t oviora_engine_stream_set_link(OvioraEngine* engine, const OvioraEngineLink* link);

/* ---- transport --------------------------------------------------------------------------------------------- */
int32_t oviora_engine_pause(OvioraEngine* engine, int32_t paused);
int32_t oviora_engine_seek(OvioraEngine* engine, double seconds);
int32_t oviora_engine_set_volume(OvioraEngine* engine, float gain, int32_t muted);
int32_t oviora_engine_select_audio_track(OvioraEngine* engine, uint64_t session_id, int32_t stream_index);

/* ---- view -------------------------------------------------------------------------------------------------- */
int32_t oviora_engine_set_view(OvioraEngine* engine, const OvioraEngineView* view);
int32_t oviora_engine_get_view(OvioraEngine* engine, OvioraEngineView* view);
int32_t oviora_engine_rotate_clockwise(OvioraEngine* engine, uint64_t session_id);
/* A/B comparison: mode 0 off, 1 split, 2 side by side ...; base = show the unprocessed side; split 0..1. */
int32_t oviora_engine_set_comparison(OvioraEngine* engine, int32_t mode, int32_t base, float split);

/* ---- enhancement settings and presets ---------------------------------------------------------------------- */
/* Flat JSON object with the documented keys (rust-motor-sinir.md, "Settings keys"); nested objects are accepted
   and read as dotted keys ({"color":{"exposure":0.3}} == {"color.exposure":0.3}). Applied onto the pending
   settings as one transaction; E_REJECTED when the engine refuses it (nothing changes then). */
int32_t oviora_engine_settings_patch_json(OvioraEngine* engine, const char* json_utf8);
/* The Neural Rendering layers of the pending settings, first to last (1..4): a JSON array of flat objects ("enabled",
   "policy", "intensity", "tone", ..., "correction.hue"). The patch takes the same keys for one layer. */
int32_t oviora_engine_nr_layers_json(OvioraEngine* engine, char* buffer, size_t capacity, size_t* needed);
int32_t oviora_engine_nr_layer_patch_json(OvioraEngine* engine, uint32_t layer, const char* json_utf8);
#define OVIORA_ENGINE_NR_LAYER_ADD 0         /* a default one behind the last; `layer`: any */
#define OVIORA_ENGINE_NR_LAYER_COPY 1        /* right behind `layer` */
#define OVIORA_ENGINE_NR_LAYER_REMOVE 2      /* E_REJECTED for the only one */
#define OVIORA_ENGINE_NR_LAYER_RESET 3       /* its look, size and anti-flicker; stays on or off */
#define OVIORA_ENGINE_NR_LAYER_AUTO_VALUES 4 /* the style's automatic correction as manual values */
#define OVIORA_ENGINE_NR_LAYER_CLEAR 5       /* one default layer again; NR stays on or off */
int32_t oviora_engine_nr_layer_action(OvioraEngine* engine, uint32_t layer, int32_t action);
int32_t oviora_engine_settings_get_json(OvioraEngine* engine, int32_t which, char* buffer, size_t capacity,
                                        size_t* needed);
/* Restores / stores the full chain (both list and node configurations) in data_dir/chain-session.v1. */
int32_t oviora_engine_session_load(OvioraEngine* engine);
int32_t oviora_engine_session_save(OvioraEngine* engine);
/* JSON array: [{"index":0,"name":"..","note":"..","kind":"list"|"node","builtin":false,"contents":7,"default":false}] */
int32_t oviora_engine_presets_json(OvioraEngine* engine, char* buffer, size_t capacity, size_t* needed);
int32_t oviora_engine_preset_apply(OvioraEngine* engine, uint32_t index);
/* Saves the pending settings; contents = OVIORA_ENGINE_PRESET_* mask. */
int32_t oviora_engine_preset_save(OvioraEngine* engine, const char* name_utf8, const char* note_utf8,
                                  uint32_t contents, int32_t replace);
int32_t oviora_engine_preset_erase(OvioraEngine* engine, uint32_t index);
int32_t oviora_engine_preset_import(OvioraEngine* engine, const char* path_utf8);
int32_t oviora_engine_preset_export(OvioraEngine* engine, uint32_t index, const char* path_utf8);

/* ---- state, taps, captures --------------------------------------------------------------------------------- */
int32_t oviora_engine_get_stats(OvioraEngine* engine, OvioraEngineStats* stats); /* stats->struct_size set by caller */
/* The less frequent texts: status, warnings, notices, audio tracks, codec/decode path, network buffering. */
int32_t oviora_engine_snapshot_json(OvioraEngine* engine, char* buffer, size_t capacity, size_t* needed);
/* The numbers of the statistics panel as JSON: the stream, each GPU stage's mean time over the last second, the frame
   budget, the GPU's load. What is not measured (yet) is null. Asked about once a second; the GPU load is only sampled
   while somebody asks. */
int32_t oviora_engine_frame_stats_json(OvioraEngine* engine, char* buffer, size_t capacity, size_t* needed);
/* Region in 0..1 of the processed frame, one copy every interval_ms; results arrive via on_subtitle_sample. */
int32_t oviora_engine_subtitle_tap(OvioraEngine* engine, int32_t enabled, float x, float y, float w, float h,
                                   uint32_t interval_ms);
/* Up to 4 normalized frame rows (x0,y0,x1,y1 each) the present pass fills from the surrounding picture; count 0 off. */
int32_t oviora_engine_set_subtitle_cover(OvioraEngine* engine, const float* rects, int32_t count);
/* Kenar ambiyansı: 0..100 % strength of the picture's blurred edge in the letter/pillar boxes (0: black bars).
   The light spreads outwards when it goes on and draws back when it goes off; fade_only != 0: only its brightness. */
int32_t oviora_engine_set_ambient_bars(OvioraEngine* engine, int32_t percent, int32_t fade_only);
int32_t oviora_engine_backdrop_tap(OvioraEngine* engine, int32_t enabled, float x, float y, float w, float h,
                                   uint32_t interval_ms);
/* Screenshot of the next presented frame (PNG; HDR as JXR). Completion: on_frame_saved. */
int32_t oviora_engine_save_frame(OvioraEngine* engine, const char* path_utf8);
/* The current poster frame; rgba may be NULL to ask for the size (capacity >= width*height*4). */
int32_t oviora_engine_get_poster(OvioraEngine* engine, uint8_t* rgba, size_t capacity, uint32_t* width,
                                 uint32_t* height);
/* The HDR coverage probe for the HDR panel (costs a small readback per second while on). */
int32_t oviora_engine_observe_hdr_coverage(OvioraEngine* engine, int32_t enabled);

#ifdef __cplusplus
}
#endif

#endif /* OVIORA_ENGINE_OVIORA_ENGINE_C_H */
