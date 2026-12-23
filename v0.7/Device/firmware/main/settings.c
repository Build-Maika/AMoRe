/* AMoRe v0.7 - 設定（NVS の名前空間 "amore"）。 */
#include <ctype.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include "app.h"
#include "esp_netif.h"
#include "nvs.h"

#define NS "amore"
#define KBPS_MIN 1000
#define KBPS_MAX 8000

static void load_str(nvs_handle_t h, const char *name, char *out, size_t cap)
{
    size_t len = cap;
    if (nvs_get_str(h, name, out, &len) != ESP_OK) {
        out[0] = '\0';
    }
}

void settings_load(settings_t *s)
{
    memset(s, 0, sizeof(*s));
    s->port = 8900;
    s->fps = 30;
    s->kbps = 6000;
    strlcpy(s->mask, "255.255.255.0", sizeof(s->mask));

    nvs_handle_t h;
    if (nvs_open(NS, NVS_READONLY, &h) != ESP_OK) {
        return; /* まだ保存していない */
    }
    load_str(h, "server", s->server, sizeof(s->server));
    load_str(h, "id", s->id, sizeof(s->id));
    load_str(h, "key", s->key, sizeof(s->key));
    load_str(h, "ip", s->ip, sizeof(s->ip));
    load_str(h, "mask", s->mask, sizeof(s->mask));
    load_str(h, "gw", s->gw, sizeof(s->gw));
    (void)nvs_get_u16(h, "port", &s->port);
    (void)nvs_get_u8(h, "fps", &s->fps);
    (void)nvs_get_u16(h, "kbps", &s->kbps);
    nvs_close(h);
}

esp_err_t settings_save(const settings_t *s)
{
    nvs_handle_t h;
    esp_err_t err = nvs_open(NS, NVS_READWRITE, &h);
    if (err != ESP_OK) {
        return err;
    }
    const struct {
        const char *name;
        const char *value;
    } strings[] = {
        {"server", s->server}, {"id", s->id},     {"key", s->key},
        {"ip", s->ip},         {"mask", s->mask}, {"gw", s->gw},
    };
    for (size_t i = 0; err == ESP_OK && i < sizeof(strings) / sizeof(strings[0]); i++) {
        err = nvs_set_str(h, strings[i].name, strings[i].value);
    }
    if (err == ESP_OK) {
        err = nvs_set_u16(h, "port", s->port);
    }
    if (err == ESP_OK) {
        err = nvs_set_u8(h, "fps", s->fps);
    }
    if (err == ESP_OK) {
        err = nvs_set_u16(h, "kbps", s->kbps);
    }
    if (err == ESP_OK) {
        err = nvs_commit(h);
    }
    nvs_close(h);
    return err;
}

static bool is_ipv4(const char *v)
{
    esp_ip4_addr_t a;
    return esp_netif_str_to_ip4(v, &a) == ESP_OK && a.addr != 0;
}

/** 10進の整数だけを受け付ける。違えば -1。 */
static long number(const char *v)
{
    char *end;
    if (!isdigit((unsigned char)v[0])) {
        return -1;
    }
    const long n = strtol(v, &end, 10);
    return *end == '\0' ? n : -1;
}

static bool all_of(const char *v, const char *extra)
{
    for (; *v; v++) {
        if (!isalnum((unsigned char)*v) && !strchr(extra, *v)) {
            return false;
        }
    }
    return true;
}

const char *settings_set(settings_t *s, const char *name, const char *value)
{
    const size_t len = strlen(value);
    if (strcmp(name, "server") == 0 || strcmp(name, "ip") == 0 || strcmp(name, "mask") == 0) {
        if (!is_ipv4(value)) {
            return "IPv4 アドレスで指定してください（例: 10.40.0.20）";
        }
        char *dst = name[0] == 's' ? s->server : name[0] == 'i' ? s->ip : s->mask;
        strlcpy(dst, value, sizeof(s->server));
    } else if (strcmp(name, "gw") == 0) {
        if (strcmp(value, "none") == 0) {
            s->gw[0] = '\0';
        } else if (!is_ipv4(value)) {
            return "IPv4 アドレスか none で指定してください";
        } else {
            strlcpy(s->gw, value, sizeof(s->gw));
        }
    } else if (strcmp(name, "port") == 0) {
        const long n = number(value);
        if (n < 1 || n > 65535) {
            return "1〜65535 で指定してください";
        }
        s->port = (uint16_t)n;
    } else if (strcmp(name, "id") == 0) {
        if (len == 0 || len >= sizeof(s->id) || !all_of(value, "-_")) {
            return "カメラID（英数字と - _。32文字まで）を指定してください";
        }
        strlcpy(s->id, value, sizeof(s->id));
    } else if (strcmp(name, "key") == 0) {
        if (len < 16 || len >= sizeof(s->key) || !all_of(value, "")) {
            return "管理Web に表示されたキー（英数字 16〜64文字）を指定してください";
        }
        strlcpy(s->key, value, sizeof(s->key));
    } else if (strcmp(name, "fps") == 0) {
        const long n = number(value);
        if (n != 25 && n != 30) {
            return "25 か 30 で指定してください";
        }
        s->fps = (uint8_t)n;
    } else if (strcmp(name, "kbps") == 0) {
        const long n = number(value);
        if (n < KBPS_MIN || n > KBPS_MAX) {
            return "1000〜8000 で指定してください";
        }
        s->kbps = (uint16_t)n;
    } else {
        return "項目は server port id key ip mask gw fps kbps のどれかです";
    }
    return NULL;
}

void settings_print(const settings_t *s)
{
    printf("server %s\nport   %u\nid     %s\nkey    %s\n", s->server[0] ? s->server : "(未設定)", s->port,
           s->id[0] ? s->id : "(未設定)", s->key[0] ? "(設定済み。表示しません)" : "(未設定)");
    printf("ip     %s\nmask   %s\ngw     %s\nfps    %u\nkbps   %u\n", s->ip[0] ? s->ip : "(未設定)", s->mask,
           s->gw[0] ? s->gw : "none", s->fps, s->kbps);
}

const char *settings_missing(const settings_t *s)
{
    if (!s->ip[0]) {
        return "ip（この機器の IP アドレス）";
    }
    if (!s->server[0]) {
        return "server（Server の IP アドレス）";
    }
    if (!s->id[0]) {
        return "id（カメラID）";
    }
    if (!s->key[0]) {
        return "key（管理Web に表示されたキー）";
    }
    return NULL;
}
