/*
 * SPDX-FileCopyrightText: 2026 Jonathan Rowny
 * SPDX-FileCopyrightText: 2026 Evgenij Spitsyn and ESP-KVM contributors
 * SPDX-License-Identifier: Apache-2.0
 *
 * AMoRe v0.7 - HDMI の取り込み（TC358743 → MIPI CSI-2 → PSRAM）。
 * ESP-KVM の capture_hw.c・capture_loop.c をもとに、rev 3.x・YUV422（UYVY）専用で書き直した。
 *
 * 監視のタスクが 200ms ごとに HDMI の状態を読み、映像が来たら受信を始め、大きさが変わった・止まった場合は作り直す。
 */
#include <string.h>

#include "app.h"
#include "driver/gpio.h"
#include "driver/i2c_master.h"
#include "driver/isp_core.h"
#include "esp_attr.h"
#include "esp_cache.h"
#include "esp_cam_ctlr.h"
#include "esp_cam_ctlr_csi.h"
#include "esp_check.h"
#include "esp_heap_caps.h"
#include "esp_ldo_regulator.h"
#include "esp_log.h"
#include "esp_private/dw_gdma.h"
#include "esp_private/esp_cache_private.h"
#include "esp_system.h"
#include "esp_timer.h"
#include "freertos/FreeRTOS.h"
#include "freertos/semphr.h"
#include "freertos/task.h"
#include "kvm_board.h"
#include "sdkconfig.h"
#include "soc/isp_struct.h"
#include "soc/mipi_csi_bridge_struct.h"
#include "tc358743.h"

static const char *TAG = "capture";

#define MAX_W 1920u
#define MAX_H 1080u
#define MIN_W 640u
#define MIN_H 480u
#define BYTES_PER_PIXEL 2u
/** 圧縮の回路は高さを 16 の倍数で読む（1080 → 1088）。 */
#define FRAME_BYTES (MAX_W * 1088u * BYTES_PER_PIXEL)
#define RING 3
#define LANES 2u
#define CSI_DT_YUV422 0x1Eu
#define MIPI_LDO_CHAN 3
#define MIPI_LDO_MV 2500

/** 映像があるのにフレームが届かないとき、受信を作り直すまでの時間。 */
#define STALL_US (2 * 1000 * 1000)
/** 作り直してもだめなとき、本体ごと再起動するまでの回数。 */
#define STALL_RESTARTS 15
/** ケーブルがあるのに映像が来ないとき、抜き差しを装って起こすまでの時間と回数。 */
#define NUDGE_FIRST_US (10LL * 1000 * 1000)
#define NUDGE_MAX 3

static tc358743_t *s_tc;
static esp_cam_ctlr_handle_t s_cam;
static isp_proc_handle_t s_isp;
static uint8_t *s_fb[RING];
static uint8_t *s_drop; /* 空きがないときの書き込み先 */
static SemaphoreHandle_t s_ready_sem;
static SemaphoreHandle_t s_run_lock; /* 受信の作り直しと、フレームの取り出しを分ける */

static portMUX_TYPE s_mux = portMUX_INITIALIZER_UNLOCKED;
static int s_writing = -1, s_ready = -1, s_held = -1;
static uint32_t s_seq;
static uint32_t s_ready_seq;
static int64_t s_ready_us;  /* s_ready が届いた時刻 */
static int64_t s_landed_us; /* 最後にフレームが届いた時刻（捨てたものも含む） */
static uint32_t s_frame_len;
static uint16_t s_w, s_h;
static capture_signal_t s_signal;

static bool IRAM_ATTR on_get_new(esp_cam_ctlr_handle_t h, esp_cam_ctlr_trans_t *trans, void *arg)
{
    (void)h;
    (void)arg;
    int pick = -1;
    portENTER_CRITICAL_ISR(&s_mux);
    for (int k = 0; k < RING; k++) {
        if (k != s_writing && k != s_ready && k != s_held) {
            pick = k;
            break;
        }
    }
    if (pick < 0 && s_writing >= 0) {
        /* 書き終わる直前のフレームが次の s_ready になるため、待っている古い方を使う。 */
        pick = s_ready;
        s_ready = -1;
    }
    s_writing = pick;
    portEXIT_CRITICAL_ISR(&s_mux);
    trans->buffer = pick >= 0 ? s_fb[pick] : s_drop;
    trans->buflen = s_frame_len;
    return false;
}

static bool IRAM_ATTR on_done(esp_cam_ctlr_handle_t h, esp_cam_ctlr_trans_t *trans, void *arg)
{
    (void)h;
    (void)arg;
    BaseType_t woken = pdFALSE;
    portENTER_CRITICAL_ISR(&s_mux);
    s_seq++;
    s_landed_us = esp_timer_get_time();
    for (int k = 0; trans && k < RING; k++) {
        if (trans->buffer == s_fb[k]) {
            s_ready = k;
            s_ready_seq = s_seq;
            s_ready_us = s_landed_us;
            break;
        }
    }
    portEXIT_CRITICAL_ISR(&s_mux);
    xSemaphoreGiveFromISR(s_ready_sem, &woken);
    return woken == pdTRUE;
}

/**
 * DMA のまとまりを残しておく。ESP-IDF v6.1 は最後のチャネルを消すとき、割り込みより先に
 * まとまりを解放するため、作り直しの瞬間に割り込むと落ちる（ESP-KVM の対策）。
 */
static void hold_gdma_group(void)
{
    static dw_gdma_channel_handle_t hold;
    if (hold) {
        return;
    }
    const dw_gdma_channel_alloc_config_t cfg = {
        .src = {.block_transfer_type = DW_GDMA_BLOCK_TRANSFER_CONTIGUOUS,
                .role = DW_GDMA_ROLE_MEM,
                .num_outstanding_requests = 1},
        .dst = {.block_transfer_type = DW_GDMA_BLOCK_TRANSFER_CONTIGUOUS,
                .role = DW_GDMA_ROLE_MEM,
                .num_outstanding_requests = 1},
        .flow_controller = DW_GDMA_FLOW_CTRL_SELF,
        .chan_priority = 0,
    };
    if (dw_gdma_new_channel(&cfg, &hold) != ESP_OK) {
        hold = NULL;
    }
}

static void csi_stop(void)
{
    if (s_cam) {
        (void)esp_cam_ctlr_stop(s_cam);
        (void)esp_cam_ctlr_disable(s_cam);
        (void)esp_cam_ctlr_del(s_cam);
        s_cam = NULL;
    }
    if (s_isp) {
        (void)esp_isp_del_processor(s_isp);
        s_isp = NULL;
    }
    s_w = s_h = 0;
}

/** 再起動の前に DMA を止める。途中で切ると次の起動が止まることがある（ESP-KVM の報告）。 */
static void quiesce(void)
{
    if (s_cam) {
        (void)esp_cam_ctlr_stop(s_cam);
    }
}

static esp_err_t csi_start(uint16_t w, uint16_t h)
{
    const esp_cam_ctlr_csi_config_t csi = {
        .ctlr_id = 0,
        .clk_src = MIPI_CSI_PHY_CLK_SRC_DEFAULT,
        .h_res = w,
        .v_res = h,
        .data_lane_num = LANES,
        .lane_bit_rate_mbps = CONFIG_AMORE_MIPI_LANE_MBPS,
        .input_data_color_type = CAM_CTLR_COLOR_YUV422_UYVY,
        .output_data_color_type = CAM_CTLR_COLOR_YUV422_UYVY,
        .queue_items = RING,
        .byte_swap_en = false,
        .bk_buffer_dis = true,
    };
    const esp_isp_processor_cfg_t isp = {
        .clk_src = ISP_CLK_SRC_DEFAULT,
        .clk_hz = 80 * 1000000,
        .input_data_source = ISP_INPUT_DATA_SOURCE_CSI,
        .input_data_color_type = ISP_COLOR_YUV422,
        .output_data_color_type = ISP_COLOR_YUV422,
        .yuv_range = ISP_COLOR_RANGE_LIMIT,
        .yuv_std = ISP_YUV_CONV_STD_BT709,
        .h_res = w,
        .v_res = h,
        .bayer_order = COLOR_RAW_ELEMENT_ORDER_BGGR,
        .flags = {.bypass_isp = true},
    };
    hold_gdma_group();
    portENTER_CRITICAL(&s_mux);
    s_writing = s_ready = -1;
    s_frame_len = (uint32_t)w * h * BYTES_PER_PIXEL;
    s_landed_us = esp_timer_get_time();
    portEXIT_CRITICAL(&s_mux);

    ESP_RETURN_ON_ERROR(esp_cam_new_csi_ctlr(&csi, &s_cam), TAG, "csi");
    const esp_cam_ctlr_evt_cbs_t cbs = {.on_get_new_trans = on_get_new, .on_trans_finished = on_done};
    ESP_RETURN_ON_ERROR(esp_cam_ctlr_register_event_callbacks(s_cam, &cbs, NULL), TAG, "callbacks");
    ESP_RETURN_ON_ERROR(esp_cam_ctlr_enable(s_cam), TAG, "enable");
    ESP_RETURN_ON_ERROR(esp_isp_new_processor(&isp, &s_isp), TAG, "isp");
    ISP.cntl.isp_en = 0;

    MIPI_CSI_BRIDGE.frame_cfg.hadr_num = w;
    MIPI_CSI_BRIDGE.frame_cfg.vadr_num = h;
    MIPI_CSI_BRIDGE.frame_cfg.has_hsync_e = 0;
    MIPI_CSI_BRIDGE.frame_cfg.vadr_num_check = 0;
    MIPI_CSI_BRIDGE.data_type_cfg.data_type_min = CSI_DT_YUV422;
    MIPI_CSI_BRIDGE.data_type_cfg.data_type_max = CSI_DT_YUV422;
    MIPI_CSI_BRIDGE.int_clr.val = 0x3F;
    /* DMA は 32bit の中でバイトを逆に並べる。元の順（U Y V Y）に戻さないと色が壊れる。 */
    MIPI_CSI_BRIDGE.host_cm_ctrl.csi_host_cm_en = 1;
    MIPI_CSI_BRIDGE.host_cm_ctrl.csi_host_cm_bypass = 1;
    MIPI_CSI_BRIDGE.host_cm_ctrl.csi_host_cm_8bit_swap = 1;

    ESP_RETURN_ON_ERROR(esp_cam_ctlr_start(s_cam), TAG, "start");
    s_w = w;
    s_h = h;
    return ESP_OK;
}

/** 使える映像か（使えない理由も記録する）。 */
static capture_signal_t judge(const tc358743_timings_t *t, bool valid)
{
    capture_signal_t s = {0};
    if (!valid) {
        return s;
    }
    s.width = t->hact;
    s.height = t->vact;
    s.hz = t->hz;
    s.interlaced = t->interlaced;
    s.too_fast = (uint64_t)t->hact * t->vact * t->hz * 16u >
                 (uint64_t)LANES * CONFIG_AMORE_MIPI_LANE_MBPS * 1000000u;
    const bool size_ok = t->hact >= MIN_W && t->hact <= MAX_W && t->vact >= MIN_H && t->vact <= MAX_H &&
                         t->hact % 16u == 0 && t->vact % 2u == 0;
    s.locked = size_ok && !s.interlaced && !s.too_fast;
    return s;
}

static void log_signal(const capture_signal_t *s)
{
    if (!s->width) {
        ESP_LOGW(TAG, "HDMI の信号がありません");
    } else if (s->locked) {
        ESP_LOGI(TAG, "HDMI %ux%u %uHz", s->width, s->height, s->hz);
    } else {
        ESP_LOGE(TAG, "HDMI %ux%u%s %uHz は使えません。カメラの出力を 1080p の 25 か 30 にしてください", s->width,
                 s->height, s->interlaced ? "i" : "p", s->hz);
    }
}

static void monitor_task(void *arg)
{
    (void)arg;
    capture_signal_t last = {0};
    bool logged = false;
    uint16_t cand_w = 0, cand_h = 0;
    int64_t quiet_since = esp_timer_get_time();
    int nudges = 0, stalls = 0;
    uint32_t seen = 0;
    for (;;) {
        vTaskDelay(pdMS_TO_TICKS(200));
        tc358743_timings_t t = {0};
        if (tc358743_get_timings(s_tc, &t) != ESP_OK) {
            continue; /* I2C の一時的な失敗 */
        }
        const bool valid = tc358743_timings_valid(&t);
        const int64_t now = esp_timer_get_time();

        /* 切り替わりの途中の値を使わないように、2回続けて同じ大きさになるのを待つ。 */
        if (valid && (t.hact != cand_w || t.vact != cand_h)) {
            cand_w = t.hact;
            cand_h = t.vact;
            continue;
        }
        if (!valid) {
            cand_w = cand_h = 0;
        }
        capture_signal_t s = judge(&t, valid);
        if (valid && s.hz == 0 && last.locked && last.width == s.width && last.height == s.height) {
            s.hz = last.hz; /* 周波数だけ一瞬読めないことがある */
        }
        portENTER_CRITICAL(&s_mux);
        s_signal = s;
        portEXIT_CRITICAL(&s_mux);
        if (!logged || s.locked != last.locked || s.width != last.width || s.height != last.height ||
            s.too_fast != last.too_fast) {
            log_signal(&s);
            logged = true;
        }

        if (!valid) {
            /* ケーブルの先に電源の入ったカメラがあるのに映像が来ない場合だけ、抜き差しを装う。 */
            if (last.width || !t.ddc5v) {
                quiet_since = now;
                nudges = 0;
            } else if (nudges < NUDGE_MAX && now - quiet_since > (NUDGE_FIRST_US << nudges)) {
                nudges++;
                ESP_LOGW(TAG, "映像が来ないため、HDMI をつなぎ直します（%d/%d）", nudges, NUDGE_MAX);
                (void)tc358743_hdmi_hotplug_reset(s_tc);
            }
        }

        portENTER_CRITICAL(&s_mux);
        const int64_t landed = s_landed_us;
        const uint32_t seq = s_seq;
        portEXIT_CRITICAL(&s_mux);
        const bool stalled = s_cam && now - landed > STALL_US;
        if (seq != seen) {
            seen = seq;
            stalls = 0; /* 作り直した後に、実際にフレームが届いた */
        }
        const bool restart = s.locked && (!last.locked || s.width != s_w || s.height != s_h || stalled);
        last = s;
        if (!restart && (s.locked || !s_cam)) {
            continue;
        }

        xSemaphoreTake(s_run_lock, portMAX_DELAY);
        csi_stop();
        if (restart) {
            if (stalled && ++stalls > STALL_RESTARTS) {
                ESP_LOGE(TAG, "取り込みが戻らないため再起動します");
                esp_restart();
            }
            if (stalled) {
                ESP_LOGW(TAG, "フレームが届かないため、受信を作り直します（%d 回目）", stalls);
            }
            (void)tc358743_reapply_csi_path_after_hdmi(s_tc);
            const esp_err_t err = csi_start(s.width, s.height);
            if (err != ESP_OK) {
                ESP_LOGE(TAG, "受信を開始できません: %s", esp_err_to_name(err));
                csi_stop();
                last.locked = false; /* 次の回でやり直す */
            }
        }
        xSemaphoreGive(s_run_lock);
    }
}

bool capture_take(capture_frame_t *out, uint32_t timeout_ms)
{
    if (xSemaphoreTake(s_ready_sem, pdMS_TO_TICKS(timeout_ms)) != pdTRUE) {
        return false;
    }
    /* release までこのロックを持ち、圧縮の途中で受信を作り直さない。 */
    xSemaphoreTake(s_run_lock, portMAX_DELAY);
    portENTER_CRITICAL(&s_mux);
    const int idx = s_w ? s_ready : -1;
    s_held = idx;
    s_ready = -1;
    out->index = idx;
    out->seq = s_ready_seq;
    out->landed_us = s_ready_us;
    out->hz = s_signal.hz;
    portEXIT_CRITICAL(&s_mux);
    if (idx < 0) {
        xSemaphoreGive(s_run_lock);
        return false;
    }
    out->data = s_fb[idx];
    out->width = s_w;
    out->height = s_h;
    return true;
}

void capture_release(void)
{
    portENTER_CRITICAL(&s_mux);
    s_held = -1;
    portEXIT_CRITICAL(&s_mux);
    xSemaphoreGive(s_run_lock);
}

void capture_signal(capture_signal_t *out)
{
    portENTER_CRITICAL(&s_mux);
    *out = s_signal;
    portEXIT_CRITICAL(&s_mux);
}

static void reset_bridge(void)
{
#if CONFIG_AMORE_TC358743_RST_GPIO >= 0
    const gpio_config_t io = {
        .pin_bit_mask = 1ULL << CONFIG_AMORE_TC358743_RST_GPIO,
        .mode = GPIO_MODE_OUTPUT,
    };
    ESP_ERROR_CHECK(gpio_config(&io));
    gpio_set_level(CONFIG_AMORE_TC358743_RST_GPIO, 0);
    vTaskDelay(pdMS_TO_TICKS(10));
    gpio_set_level(CONFIG_AMORE_TC358743_RST_GPIO, 1);
    vTaskDelay(pdMS_TO_TICKS(200));
#else
    vTaskDelay(pdMS_TO_TICKS(500));
#endif
}

esp_err_t capture_init(uint8_t fps)
{
    s_ready_sem = xSemaphoreCreateBinary();
    s_run_lock = xSemaphoreCreateMutex();
    ESP_RETURN_ON_FALSE(s_ready_sem && s_run_lock, ESP_ERR_NO_MEM, TAG, "semaphore");

    size_t align = 64;
    (void)esp_cache_get_alignment(MALLOC_CAP_SPIRAM | MALLOC_CAP_DMA, &align);
    for (int i = 0; i <= RING; i++) {
        uint8_t *p = heap_caps_aligned_calloc(align, 1, FRAME_BYTES, MALLOC_CAP_DMA | MALLOC_CAP_SPIRAM);
        ESP_RETURN_ON_FALSE(p, ESP_ERR_NO_MEM, TAG, "映像用のメモリーが足りません");
        /* 1080 行より下の詰め物（16 の倍数にする分）の 0 を PSRAM へ書き出す。 */
        (void)esp_cache_msync(p, FRAME_BYTES, ESP_CACHE_MSYNC_FLAG_DIR_C2M | ESP_CACHE_MSYNC_FLAG_UNALIGNED);
        *(i < RING ? &s_fb[i] : &s_drop) = p;
    }

    esp_ldo_channel_handle_t ldo = NULL;
    const esp_ldo_channel_config_t ldo_cfg = {.chan_id = MIPI_LDO_CHAN, .voltage_mv = MIPI_LDO_MV};
    ESP_RETURN_ON_ERROR(esp_ldo_acquire_channel(&ldo_cfg, &ldo), TAG, "ldo");

    reset_bridge();
    i2c_master_bus_handle_t bus = NULL;
    const i2c_master_bus_config_t i2c = {
        .i2c_port = I2C_NUM_0,
        .sda_io_num = CONFIG_AMORE_I2C_SDA_GPIO,
        .scl_io_num = CONFIG_AMORE_I2C_SCL_GPIO,
        .clk_source = I2C_CLK_SRC_DEFAULT,
        .glitch_ignore_cnt = 7,
        .flags = {.enable_internal_pullup = 1},
    };
    ESP_RETURN_ON_ERROR(i2c_new_master_bus(&i2c, &bus), TAG, "i2c");
    ESP_RETURN_ON_ERROR(tc358743_probe(bus, NULL, &s_tc), TAG,
                        "HDMI 変換基板（TC358743）が応答しません。ケーブルの向きと差し込みを確認してください");
    (void)tc358743_set_edid_profile(s_tc, fps == 25 ? TC358743_EDID_FULL_16BPP : TC358743_EDID_1080P30);
    ESP_RETURN_ON_ERROR(tc358743_init_streaming(s_tc), TAG, "tc358743");
    tc358743_set_csi_uyvy422(s_tc, true);
    ESP_RETURN_ON_ERROR(tc358743_enable_hdmi_output(s_tc), TAG, "hdmi");

    (void)esp_register_shutdown_handler(quiesce);
    ESP_RETURN_ON_FALSE(xTaskCreatePinnedToCore(monitor_task, "hdmi", 4096, NULL, 6, NULL, 0) == pdPASS,
                        ESP_ERR_NO_MEM, TAG, "task");
    return ESP_OK;
}
