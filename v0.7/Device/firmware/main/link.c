/*
 * AMoRe v0.7 - Server との通信（AMoRe Link）。
 *
 * 送受信は1つのタスクで行い、圧縮のタスクとはロックで分ける。再接続・再送・速さの調整は Rust 側が行う。
 */
#include <errno.h>
#include <limits.h>
#include <stdio.h>
#include <string.h>

#include "amore_device.h"
#include "app.h"
#include "driver/temperature_sensor.h"
#include "esp_check.h"
#include "esp_log.h"
#include "esp_task_wdt.h"
#include "esp_timer.h"
#include "freertos/FreeRTOS.h"
#include "freertos/semphr.h"
#include "freertos/task.h"
#include "lwip/sockets.h"

static const char *TAG = "link";

/** 再送のために残す時間。Server の待ち時間（120ms）と、IDR の塊を送る時間より長くする。 */
#define HOLD_MS 500
/** 送る速さの上限（映像の上限に対する倍率）。IDR の塊をならして送る。 */
#define PACE_FACTOR 3
/** 続けて送る数。受信の処理も回す。 */
#define BURST 16

static AmoreDevice *s_dev;
static SemaphoreHandle_t s_lock;
static struct sockaddr_in s_server;
static temperature_sensor_handle_t s_temp;
static AmoreStatus s_status = {.temp_x10 = INT16_MIN};
static AmoreStats s_stats;

static uint64_t now_ms(void)
{
    return (uint64_t)(esp_timer_get_time() / 1000);
}

static void lock(void)
{
    xSemaphoreTake(s_lock, portMAX_DELAY);
}

static void unlock(void)
{
    xSemaphoreGive(s_lock);
}

static int open_socket(void)
{
    const int fd = socket(AF_INET, SOCK_DGRAM, IPPROTO_UDP);
    if (fd < 0) {
        return -1;
    }
    /* Server 以外からのデータグラムを受けない。 */
    if (connect(fd, (struct sockaddr *)&s_server, sizeof(s_server)) != 0) {
        close(fd);
        return -1;
    }
    return fd;
}

/** 1つ送る。送信用のメモリーが一時的に足りないだけなら少し待つ（だめなら再送に任せる）。 */
static void send_datagram(int fd, const uint8_t *data, size_t len)
{
    for (int i = 0; i < 3; i++) {
        if (send(fd, data, len, 0) >= 0 || (errno != ENOMEM && errno != ENOBUFS)) {
            return;
        }
        vTaskDelay(1);
    }
}

static const char *reject_text(uint8_t r)
{
    switch (r) {
    case 1:
        return "カメラIDかキーが違います（管理Web の「機器の設定」を確認）";
    case 2:
        return "Server が受けられません";
    case 3:
        return "Server と機器の版が違います";
    default:
        return NULL;
    }
}

static void watch_state(void)
{
    static uint8_t state = UINT8_MAX, reject;
    if (s_stats.state != state) {
        state = s_stats.state;
        static const char *const names[] = {"再接続待ち", "接続中", "送信中"};
        ESP_LOGI(TAG, "%s", state < 3 ? names[state] : "?");
    }
    if (s_stats.reject != reject) {
        reject = s_stats.reject;
        if (reject_text(reject)) {
            ESP_LOGE(TAG, "%s", reject_text(reject));
        }
    }
}

static void link_task(void *arg)
{
    (void)arg;
    static uint8_t in[AMORE_MAX_DATAGRAM], out[AMORE_MAX_DATAGRAM];
    int fd = -1;
    uint64_t next_status = 0;
    ESP_ERROR_CHECK(esp_task_wdt_add(NULL));
    for (;;) {
        esp_task_wdt_reset();
        if (fd < 0 && (fd = open_socket()) < 0) {
            vTaskDelay(pdMS_TO_TICKS(500));
            continue;
        }

        for (int i = 0; i < BURST; i++) {
            const int n = recv(fd, in, sizeof(in), MSG_DONTWAIT);
            if (n <= 0) {
                break;
            }
            lock();
            amore_device_receive(s_dev, in, (size_t)n, now_ms());
            unlock();
        }

        int sent = 0;
        while (sent < BURST) {
            const uint8_t *data;
            lock();
            const size_t n = amore_device_poll(s_dev, now_ms(), &data);
            if (n > 0 && n <= sizeof(out)) {
                memcpy(out, data, n);
            }
            unlock();
            if (n == 0 || n > sizeof(out)) {
                break;
            }
            send_datagram(fd, out, n);
            sent++;
        }

        if (now_ms() >= next_status) {
            next_status = now_ms() + 1000;
            capture_signal_t sig;
            capture_signal(&sig);
            float celsius;
            lock();
            s_status.uptime_s = (uint32_t)(now_ms() / 1000);
            s_status.hdmi_locked = sig.locked;
            s_status.width = sig.width;
            s_status.height = sig.height;
            s_status.temp_x10 = s_temp && temperature_sensor_get_celsius(s_temp, &celsius) == ESP_OK
                                    ? (int16_t)(celsius * 10.0f)
                                    : INT16_MIN;
            amore_device_set_status(s_dev, &s_status);
            amore_device_stats(s_dev, &s_stats);
            unlock();
            watch_state();
        }
        /* 送るものが残っていれば続ける。1ms ごとに他のタスクへ譲る。 */
        vTaskDelay(1);
    }
}

esp_err_t link_start(const settings_t *s)
{
    s_server = (struct sockaddr_in){
        .sin_family = AF_INET,
        .sin_port = htons(s->port),
        .sin_addr.s_addr = inet_addr(s->server),
    };
    const uint32_t max_kbps = s->kbps * 4u / 3u;
    const AmoreConfig cfg = {
        .id = s->id,
        .key = s->key,
        .max_kbps = max_kbps,
        .hold_ms = HOLD_MS,
        .pace_kbps = max_kbps * PACE_FACTOR,
        .audio = false,
    };
    s_dev = amore_device_new(&cfg);
    s_lock = xSemaphoreCreateMutex();
    ESP_RETURN_ON_FALSE(s_dev && s_lock, ESP_ERR_NO_MEM, TAG, "初期化できません");

    temperature_sensor_config_t temp = TEMPERATURE_SENSOR_CONFIG_DEFAULT(-10, 110);
    if (temperature_sensor_install(&temp, &s_temp) != ESP_OK || temperature_sensor_enable(s_temp) != ESP_OK) {
        ESP_LOGW(TAG, "温度を測れません");
        s_temp = NULL;
    }
    ESP_RETURN_ON_FALSE(xTaskCreatePinnedToCore(link_task, "link", 8192, NULL, 10, NULL, 0) == pdPASS,
                        ESP_ERR_NO_MEM, TAG, "task");
    return ESP_OK;
}

void link_video(const encoded_t *e, int64_t pts_us)
{
    lock();
    (void)amore_device_video(s_dev, e->data, e->len, (uint64_t)pts_us * 9 / 100, now_ms());
    unlock();
}

bool link_take_idr_request(void)
{
    lock();
    const bool want = amore_device_take_idr_request(s_dev);
    unlock();
    return want;
}

void link_report(uint16_t fps_x100, uint32_t kbps, uint32_t dropped)
{
    lock();
    s_status.fps_x100 = fps_x100;
    s_status.video_kbps = kbps;
    s_status.dropped_frames = dropped;
    unlock();
}

bool link_streaming(void)
{
    return s_stats.state == 2;
}

void link_print(void)
{
    if (!s_dev) {
        printf("通信: 設定が足りないため始めていません\n");
        return;
    }
    lock();
    const AmoreStats st = s_stats;
    const AmoreStatus v = s_status;
    unlock();
    static const char *const names[] = {"再接続待ち", "接続中", "送信中"};
    printf("LAN: %s\n", eth_link_up() ? "接続" : "切断");
    printf("通信: %s 往復 %u ms / 送信 %lu 再送 %lu あふれ %lu / 接続 %lu 回\n", st.state < 3 ? names[st.state] : "?",
           st.rtt_ms, (unsigned long)st.sent, (unsigned long)st.retransmitted, (unsigned long)st.overflowed,
           (unsigned long)st.connects);
    if (reject_text(st.reject)) {
        printf("      %s\n", reject_text(st.reject));
    }
    printf("圧縮: %u.%02u fps / %lu kbps / 捨てたフレーム %lu\n", v.fps_x100 / 100, v.fps_x100 % 100,
           (unsigned long)v.video_kbps, (unsigned long)v.dropped_frames);
    if (v.temp_x10 != INT16_MIN) {
        printf("温度: %d.%d ℃\n", v.temp_x10 / 10, v.temp_x10 < 0 ? -(v.temp_x10 % 10) : v.temp_x10 % 10);
    }
}
