/*
 * AMoRe v0.7 - USB シリアルのコマンド（115200bps）。
 *
 * 基板によって USB 端子が UART 変換チップ経由の場合と、P4 内蔵の USB シリアルの場合があるため、両方で受ける。
 */
#include <stdio.h>
#include <string.h>

#include "app.h"
#include "driver/uart.h"
#include "driver/usb_serial_jtag.h"
#include "esp_system.h"
#include "freertos/FreeRTOS.h"
#include "freertos/semphr.h"
#include "freertos/task.h"
#include "nvs_flash.h"

#define LINE_MAX_LEN 128

static settings_t s_edit; /* 編集中の設定（save で保存） */
static SemaphoreHandle_t s_lock;

static void help(void)
{
    printf("コマンド:\n"
           "  show              設定を表示する\n"
           "  set <項目> <値>   設定を変える（server port id key ip mask gw fps kbps）\n"
           "  save              保存して再起動する\n"
           "  status            映像・通信の状態を表示する\n"
           "  reboot            再起動する（保存していない変更は消える）\n"
           "  erase yes         設定を全部消して再起動する\n");
}

static void run(char *line)
{
    char *save = NULL;
    const char *cmd = strtok_r(line, " \t", &save);
    const char *a = strtok_r(NULL, " \t", &save);
    const char *b = strtok_r(NULL, " \t", &save);
    if (!cmd) {
        return;
    }
    if (strcmp(cmd, "show") == 0) {
        settings_print(&s_edit);
    } else if (strcmp(cmd, "set") == 0 && a && b) {
        const char *err = settings_set(&s_edit, a, b);
        printf("%s\n", err ? err : "OK（save で保存して再起動します）");
    } else if (strcmp(cmd, "save") == 0) {
        const esp_err_t err = settings_save(&s_edit);
        if (err != ESP_OK) {
            printf("保存できません: %s\n", esp_err_to_name(err));
            return;
        }
        printf("保存しました。再起動します\n");
        vTaskDelay(pdMS_TO_TICKS(200));
        esp_restart();
    } else if (strcmp(cmd, "status") == 0) {
        app_print_status();
    } else if (strcmp(cmd, "reboot") == 0) {
        esp_restart();
    } else if (strcmp(cmd, "erase") == 0 && a && strcmp(a, "yes") == 0) {
        printf("設定を消して再起動します\n");
        (void)nvs_flash_deinit();
        const esp_err_t err = nvs_flash_erase();
        if (err != ESP_OK) {
            printf("消去できません: %s\n", esp_err_to_name(err));
        }
        vTaskDelay(pdMS_TO_TICKS(200));
        esp_restart();
    } else {
        help();
    }
}

typedef int (*read_fn)(uint8_t *buf, size_t len);

static int read_uart(uint8_t *buf, size_t len)
{
    return uart_read_bytes(UART_NUM_0, buf, len, portMAX_DELAY);
}

static int read_usb(uint8_t *buf, size_t len)
{
    return usb_serial_jtag_read_bytes(buf, len, portMAX_DELAY);
}

static void console_task(void *arg)
{
    const read_fn read = (read_fn)arg;
    char line[LINE_MAX_LEN];
    size_t n = 0;
    for (;;) {
        uint8_t c;
        if (read(&c, 1) != 1) {
            continue;
        }
        if (c == '\r' || c == '\n') {
            if (n == 0) {
                continue;
            }
            line[n] = '\0';
            putchar('\n');
            xSemaphoreTake(s_lock, portMAX_DELAY);
            run(line);
            printf("> ");
            fflush(stdout);
            xSemaphoreGive(s_lock);
            n = 0;
        } else if (c == 0x08 || c == 0x7F) {
            if (n > 0) {
                n--;
                printf("\b \b");
                fflush(stdout);
            }
        } else if (c >= 0x20 && c < 0x7F && n < sizeof(line) - 1) {
            line[n++] = (char)c;
            putchar(c);
            fflush(stdout);
        }
    }
}

void console_start(const settings_t *current)
{
    s_edit = *current;
    s_lock = xSemaphoreCreateMutex();
    if (!s_lock) {
        return;
    }
    if (uart_driver_install(UART_NUM_0, 1024, 0, 0, NULL, 0) == ESP_OK) {
        xTaskCreate(console_task, "console_uart", 4096, (void *)read_uart, 2, NULL);
    }
    usb_serial_jtag_driver_config_t usb = USB_SERIAL_JTAG_DRIVER_CONFIG_DEFAULT();
    if (usb_serial_jtag_driver_install(&usb) == ESP_OK) {
        xTaskCreate(console_task, "console_usb", 4096, (void *)read_usb, 2, NULL);
    }
}
