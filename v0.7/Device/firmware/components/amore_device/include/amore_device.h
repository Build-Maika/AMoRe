/*
 * AMoRe v0.7 - 圧縮済みの映像を TS にして AMoRe Link で送る（Rust の amore-device-ffi の C ABI）。
 *
 * 1つの AmoreDevice を複数のタスクから同時に使わないこと（呼び出し側でロックする）。
 * 構造体と関数は Device/crates/amore-device-ffi/src/lib.rs と同じ並びにする。
 */
#pragma once

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/** データグラムの最大の大きさ。 */
#define AMORE_MAX_DATAGRAM 1400

typedef struct AmoreDevice AmoreDevice;

typedef struct {
    const char *id;
    const char *key;
    uint32_t max_kbps;  /**< 映像の上限。hold_ms と合わせて再送用のメモリーの大きさを決める */
    uint32_t hold_ms;   /**< 再送のために残す時間 */
    uint32_t pace_kbps; /**< 送る速さの上限 */
    bool audio;
} AmoreConfig;

typedef struct {
    uint32_t uptime_s;
    uint32_t video_kbps;
    uint32_t dropped_frames;
    uint16_t width;
    uint16_t height;
    uint16_t fps_x100;
    int16_t temp_x10; /**< 0.1℃。INT16_MIN なら不明 */
    bool hdmi_locked;
} AmoreStatus;

typedef struct {
    uint32_t sent;
    uint32_t retransmitted;
    uint32_t overflowed;
    uint32_t connects;
    uint16_t rtt_ms;
    uint8_t state;  /**< 0: 再接続待ち 1: 認証中 2: 送信中 */
    uint8_t reject; /**< 0: なし 1: ID かキーが違う 2: Server が受けられない 3: 版が違う */
} AmoreStats;

AmoreDevice *amore_device_new(const AmoreConfig *cfg);
void amore_device_set_status(AmoreDevice *d, const AmoreStatus *status);
bool amore_device_video(AmoreDevice *d, const uint8_t *data, size_t len, uint64_t pts_90k, uint64_t now_ms);
void amore_device_audio(AmoreDevice *d, const uint8_t *data, size_t len, uint64_t pts_90k, uint64_t now_ms);
bool amore_device_take_idr_request(AmoreDevice *d);
void amore_device_receive(AmoreDevice *d, const uint8_t *data, size_t len, uint64_t now_ms);
size_t amore_device_poll(AmoreDevice *d, uint64_t now_ms, const uint8_t **data);
void amore_device_stats(const AmoreDevice *d, AmoreStats *stats);

#ifdef __cplusplus
}
#endif
