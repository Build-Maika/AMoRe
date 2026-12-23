/* AMoRe v0.7 - HDMI 機器のファームウェア（各ファイルの境界）。 */
#pragma once

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#include "esp_err.h"

/* ---- settings.c：NVS に保存する設定 ---- */
typedef struct {
    char server[16]; /**< Server（冗長構成ではカメラ用の共通IP）の IPv4 アドレス */
    uint16_t port;
    char id[33];
    char key[65];
    char ip[16]; /**< この機器の固定IP */
    char mask[16];
    char gw[16]; /**< Server が同じネットワークにあるなら空でよい */
    uint8_t fps; /**< 25 か 30 */
    uint16_t kbps;
} settings_t;

void settings_load(settings_t *s);
esp_err_t settings_save(const settings_t *s);
/** 項目を設定する。間違いなら理由（なければ NULL）を返す。 */
const char *settings_set(settings_t *s, const char *name, const char *value);
void settings_print(const settings_t *s);
/** 送信に必要な項目がそろっているか。足りなければ理由を返す。 */
const char *settings_missing(const settings_t *s);

/* ---- console.c：USB シリアルのコマンド ---- */
void console_start(const settings_t *current);

/* ---- eth.c ---- */
esp_err_t eth_init(const settings_t *s);
bool eth_link_up(void);

/* ---- capture.c：HDMI → CSI → PSRAM ---- */
typedef struct {
    const uint8_t *data;
    int index;
    uint16_t width;
    uint16_t height;
    uint8_t hz;
    uint32_t seq;       /**< 取り込んだフレームの通し番号（抜けがわかる） */
    int64_t landed_us;
} capture_frame_t;

typedef struct {
    bool locked;    /**< 使える映像が来ている */
    uint16_t width;
    uint16_t height;
    uint8_t hz;
    bool interlaced;
    bool too_fast;  /**< CSI で送れない（1080p50/60 など） */
} capture_signal_t;

esp_err_t capture_init(uint8_t fps);
/** 新しいフレームを待つ。返したフレームは capture_release() まで書き換わらない。 */
bool capture_take(capture_frame_t *out, uint32_t timeout_ms);
void capture_release(void);
void capture_signal(capture_signal_t *out);

/* ---- encoder.c：YUV422 → H.264 ---- */
typedef struct {
    uint8_t *data;
    size_t len;
    bool idr;
} encoded_t;

/** 起動直後、内蔵 RAM が空いているうちに確保する。 */
esp_err_t encoder_init(uint8_t fps, uint32_t kbps);
esp_err_t encoder_encode(const capture_frame_t *f, uint8_t fps, encoded_t *out);
void encoder_request_idr(void);

/* ---- link.c：AMoRe Link ---- */
esp_err_t link_start(const settings_t *s);
void link_video(const encoded_t *e, int64_t pts_us);
bool link_take_idr_request(void);
/** 圧縮の状況を伝える（1秒ごと）。 */
void link_report(uint16_t fps_x100, uint32_t kbps, uint32_t dropped);
void link_print(void);
bool link_streaming(void);

/* ---- main.c ---- */
void app_print_status(void);
