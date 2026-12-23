/*
 * SPDX-FileCopyrightText: 2026 Evgenij Spitsyn and ESP-KVM contributors
 * SPDX-License-Identifier: Apache-2.0
 *
 * AMoRe v0.7 - H.264 の圧縮（ESP32-P4 の回路）。ESP-KVM の capture_h264.c をもとに、rev 3.x 専用で書き直した。
 *
 * - 取り込んだ YUV422（UYVY）を変換せずに渡す。
 * - 回路は SPS・PPS を IDR ごとに付ける。色の範囲と「並べ替えなし」を SPS に書き足す（h264_sps.c）。
 * - 回路は大きさが変わるたびに作り直す。内蔵 RAM を連続で約 135KB 使うため、起動直後に確保して持ち続ける（h264_ref_pool.c）。
 */
#include "app.h"
#include "esp_cache.h"
#include "esp_check.h"
#include "esp_h264_alloc.h"
#include "esp_h264_enc_single_hw.h"
#include "esp_log.h"
#include "h264_sps.h"

static const char *TAG = "encoder";

#define ALIGN16(v) (((uint32_t)(v) + 15u) & ~15u)
/** 出力の最大。8Mbps の IDR はこれよりずっと小さい。 */
#define OUT_CAP (1024u * 1024u)
#define QP_MIN 18
/** 動きの多い映像を上限のビットレートに収められるように、ESP-KVM（静止画が中心）の 32 より広げる。 */
#define QP_MAX 45

static esp_h264_enc_handle_t s_enc;
static esp_h264_enc_param_hw_handle_t s_param;
static uint16_t s_w, s_h;
static uint8_t s_fps, s_gop;
static uint32_t s_bitrate;
static uint8_t *s_out;
static uint32_t s_out_len;
static volatile bool s_want_idr;

static void close_encoder(void)
{
    if (s_enc) {
        (void)esp_h264_enc_close(s_enc);
        (void)esp_h264_enc_del(s_enc);
    }
    s_enc = NULL;
    s_param = NULL;
    s_w = s_h = 0;
}

static esp_err_t open_encoder(uint16_t w, uint16_t h, uint8_t fps)
{
    close_encoder();
    const esp_h264_enc_cfg_hw_t cfg = {
        .pic_type = ESP_H264_RAW_FMT_UYVY,
        .gop = fps, /* 1秒 */
        .fps = fps,
        .res = {.width = w, .height = h},
        .rc = {.bitrate = s_bitrate, .qp_min = QP_MIN, .qp_max = QP_MAX},
    };
    esp_h264_err_t err = esp_h264_enc_hw_new(&cfg, &s_enc);
    if (err != ESP_H264_ERR_OK) {
        s_enc = NULL;
        ESP_LOGE(TAG, "%ux%u の圧縮を準備できません（%d）", w, h, (int)err);
        return err == ESP_H264_ERR_MEM ? ESP_ERR_NO_MEM : ESP_FAIL;
    }
    err = esp_h264_enc_open(s_enc);
    if (err != ESP_H264_ERR_OK) {
        ESP_LOGE(TAG, "圧縮を開始できません（%d）", (int)err);
        (void)esp_h264_enc_del(s_enc);
        s_enc = NULL;
        return ESP_FAIL;
    }
    (void)esp_h264_enc_hw_get_param_hd(s_enc, &s_param);
    s_w = w;
    s_h = h;
    s_fps = s_gop = fps;
    ESP_LOGI(TAG, "H.264 %ux%u %ufps %lukbps", w, h, fps, (unsigned long)(s_bitrate / 1000));
    return ESP_OK;
}

esp_err_t encoder_init(uint8_t fps, uint32_t kbps)
{
    s_bitrate = kbps * 1000u;
    s_out = esp_h264_aligned_calloc(128, 1, OUT_CAP, &s_out_len, ESP_H264_MEM_SPIRAM);
    ESP_RETURN_ON_FALSE(s_out, ESP_ERR_NO_MEM, TAG, "出力のメモリーが足りません");
    return open_encoder(1920, 1080, fps);
}

void encoder_request_idr(void)
{
    s_want_idr = true;
}

/** GOP の長さを変えると新しい GOP が始まる（回路には IDR を求める機能がない）。長さは2つの値を行き来する。 */
static void force_idr(void)
{
    const uint8_t next = s_gop == s_fps ? (uint8_t)(s_fps - 1) : s_fps;
    if (s_param && esp_h264_enc_set_gop(&s_param->base, next) == ESP_H264_ERR_OK) {
        s_gop = next;
    }
}

esp_err_t encoder_encode(const capture_frame_t *f, uint8_t fps, encoded_t *out)
{
    if (!s_enc || f->width != s_w || f->height != s_h || fps != s_fps) {
        ESP_RETURN_ON_ERROR(open_encoder(f->width, f->height, fps), TAG, "open");
        s_want_idr = false; /* 作り直した直後は IDR */
    } else if (s_want_idr) {
        s_want_idr = false;
        force_idr();
    }

    esp_h264_enc_in_frame_t in = {
        .raw_data = {.buffer = (uint8_t *)f->data, .len = ALIGN16(f->width) * ALIGN16(f->height) * 2u},
        .pts = (uint32_t)(f->landed_us / 1000),
    };
    esp_h264_enc_out_frame_t enc = {.raw_data = {.buffer = s_out, .len = s_out_len}};
    const esp_h264_err_t err = esp_h264_enc_process(s_enc, &in, &enc);
    if (err != ESP_H264_ERR_OK) {
        ESP_LOGW(TAG, "圧縮に失敗しました（%d）", (int)err);
        s_want_idr = true;
        return ESP_FAIL;
    }
    out->data = s_out;
    out->len = enc.length;
    out->idr = enc.frame_type == ESP_H264_FRAME_TYPE_IDR;
    if (out->idr) {
        /* TC358743 は 0〜255 の範囲（full range）で出す。 */
        out->len = h264_sps_patch(s_out, out->len, s_out_len, true);
        /* CPU で書き換えた内容が、次のフレームの DMA の後で書き戻されないように、今書き戻す。 */
        (void)esp_cache_msync(s_out, out->len, ESP_CACHE_MSYNC_FLAG_DIR_C2M | ESP_CACHE_MSYNC_FLAG_UNALIGNED);
    }
    return ESP_OK;
}
