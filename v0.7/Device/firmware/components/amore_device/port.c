/* AMoRe v0.7 - Rust 側（amore-device-ffi）が使う機能。 */
#include <stddef.h>
#include <stdint.h>

#include "esp_heap_caps.h"
#include "esp_log.h"
#include "esp_random.h"
#include "esp_system.h"

void *amore_port_alloc(size_t size, size_t align)
{
    return heap_caps_aligned_alloc(align < 4 ? 4 : align, size, MALLOC_CAP_SPIRAM | MALLOC_CAP_8BIT);
}

void amore_port_free(void *ptr)
{
    heap_caps_free(ptr);
}

void amore_port_random(uint8_t *buf, size_t len)
{
    esp_fill_random(buf, len);
}

_Noreturn void amore_port_panic(const char *msg, uint32_t line)
{
    ESP_LOGE("amore_device", "%s (line %u)", msg, (unsigned)line);
    esp_system_abort(msg);
}
