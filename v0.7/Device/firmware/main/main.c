/*
 * AMoRe v0.7 - HDMI 機器（ESP32-P4）。
 *
 * カメラの HDMI を受け、H.264 に圧縮し、AMoRe Link で Server へ送る。電源を入れると自動で始まる。
 * 設定は USB シリアル（console.c）。設定が足りない間は、映像の確認（status）だけできる。
 */
#include <stdio.h>

#include "app.h"
#include "driver/gpio.h"
#include "esp_app_desc.h"
#include "esp_log.h"
#include "esp_system.h"
#include "esp_task_wdt.h"
#include "esp_timer.h"
#include "freertos/FreeRTOS.h"
#include "freertos/task.h"
#include "nvs_flash.h"
#include "sdkconfig.h"

static const char *TAG = "amore";

static settings_t s_cfg;
static bool s_linked;
static const char *s_problem; /* 起動時に見つかった問題 */

/** 何フレームに1枚を圧縮するか（720p60 などを設定の fps に近づける）。 */
static uint8_t divider(uint8_t hz, uint8_t fps)
{
    const uint8_t div = (uint8_t)((hz + fps / 2u) / fps);
    return div ? div : 1;
}

static void encode_task(void *arg)
{
    (void)arg;
    uint32_t next_seq = 0;
    uint32_t dropped = 0, frames = 0, bytes = 0;
    int64_t window = esp_timer_get_time();
    uint8_t hz = s_cfg.fps;
    ESP_ERROR_CHECK(esp_task_wdt_add(NULL));
    for (;;) {
        esp_task_wdt_reset();
        const int64_t now = esp_timer_get_time();
        if (now - window >= 1000000) {
            const int64_t us = now - window;
            if (s_linked) {
                link_report((uint16_t)(frames * 100000000LL / us), (uint32_t)(bytes * 8000LL / us), dropped);
            }
            window = now;
            frames = bytes = 0;
        }
        capture_frame_t f;
        if (!capture_take(&f, 500)) {
            continue;
        }
        if (f.hz) {
            hz = f.hz; /* 一瞬読めないことがあるため、前の値を残す */
        }
        const uint8_t div = divider(hz, s_cfg.fps);
        if (next_seq && (int32_t)(f.seq - next_seq) < 0) {
            capture_release(); /* 間引き */
            continue;
        }
        if (next_seq) {
            dropped += (f.seq - next_seq) / div;
        }
        next_seq = f.seq + div;

        if (s_linked && link_take_idr_request()) {
            encoder_request_idr();
        }
        encoded_t e;
        /* 測った値は 29〜31 のように揺れる。変わるたびに回路を作り直さないよう、25 か 30 に丸める。 */
        const uint8_t fps = hz / div < 28 ? 25 : 30;
        const esp_err_t err = encoder_encode(&f, fps, &e);
        capture_release();
        if (err == ESP_ERR_NO_MEM) {
            ESP_LOGE(TAG, "圧縮のメモリーが足りないため再起動します");
            esp_restart();
        }
        if (err != ESP_OK) {
            dropped++;
            vTaskDelay(pdMS_TO_TICKS(10));
            continue;
        }
        frames++;
        bytes += e.len;
        if (s_linked) {
            link_video(&e, f.landed_us);
        }
    }
}

void app_print_status(void)
{
    printf("AMoRe HDMI 機器 v%s / 起動から %lld 秒\n", esp_app_get_description()->version,
           (long long)(esp_timer_get_time() / 1000000));
    if (s_problem) {
        printf("問題: %s\n", s_problem);
    }
    capture_signal_t s;
    capture_signal(&s);
    if (!s.width) {
        printf("HDMI: 信号なし\n");
    } else {
        printf("HDMI: %ux%u%s %uHz%s\n", s.width, s.height, s.interlaced ? "i" : "p", s.hz,
               s.locked ? "" : "（使えません。1080p の 25 か 30 にしてください）");
    }
    link_print();
}

/** 点灯: 送信中 / 1秒ごと: Server へ接続中 / 速い点滅: HDMI の信号なし・起動時の問題 */
static void led_loop(void)
{
#if CONFIG_AMORE_LED_GPIO >= 0
    gpio_reset_pin(CONFIG_AMORE_LED_GPIO);
    gpio_set_direction(CONFIG_AMORE_LED_GPIO, GPIO_MODE_OUTPUT);
    for (uint32_t n = 0;; n++) {
        capture_signal_t s;
        capture_signal(&s);
        const bool ok = s.locked && !s_problem;
        const bool on = !ok ? (n & 1u) : link_streaming() ? true : (n / 5u) & 1u;
        gpio_set_level(CONFIG_AMORE_LED_GPIO, on);
        vTaskDelay(pdMS_TO_TICKS(100));
    }
#endif
}

void app_main(void)
{
    esp_err_t err = nvs_flash_init();
    if (err == ESP_ERR_NVS_NO_FREE_PAGES || err == ESP_ERR_NVS_NEW_VERSION_FOUND) {
        ESP_LOGE(TAG, "設定の領域を読めないため初期化します");
        ESP_ERROR_CHECK(nvs_flash_erase());
        err = nvs_flash_init();
    }
    ESP_ERROR_CHECK(err);
    settings_load(&s_cfg);
    console_start(&s_cfg);

    /* 圧縮の回路は連続した内蔵 RAM が要るため、ほかより先に確保する。 */
    const bool encoder_ok = encoder_init(s_cfg.fps, s_cfg.kbps) == ESP_OK;
    const bool capture_ok = encoder_ok && capture_init(s_cfg.fps) == ESP_OK;
    if (!encoder_ok) {
        s_problem = "H.264 の圧縮を準備できません";
    } else if (!capture_ok) {
        s_problem = "HDMI 変換基板を使えません（ケーブルを確認して再起動してください）";
    }

    const char *missing = settings_missing(&s_cfg);
    if (missing) {
        ESP_LOGW(TAG, "設定が足りません: %s。シリアルで help と入力してください", missing);
    } else if (eth_init(&s_cfg) != ESP_OK) {
        s_problem = "有線 LAN を使えません";
    } else {
        /* HDMI に問題があっても Server へつなぎ、管理Web で気づけるようにする。 */
        s_linked = link_start(&s_cfg) == ESP_OK;
        if (!s_linked) {
            s_problem = "Server との通信を始められません";
        }
    }
    if (s_problem) {
        ESP_LOGE(TAG, "%s", s_problem);
    }
    if (capture_ok && xTaskCreatePinnedToCore(encode_task, "encode", 8192, NULL, 12, NULL, 1) != pdPASS) {
        s_problem = "圧縮のタスクを作れません";
    }
    led_loop();
}
