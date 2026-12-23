/*
 * SPDX-FileCopyrightText: 2026 Evgenij Spitsyn and ESP-KVM contributors
 * SPDX-License-Identifier: Apache-2.0
 *
 * ESP-KVM の kvm_bridge.c のうち、tc358743.c が使う部分（AMoRe 用の EDID に差し替え）。
 */
#include <string.h>

#include "edid_data.h"
#include "kvm_bridge.h"

/* 名前は ESP-KVM のまま使い、中身を AMoRe の2種類に割り当てる。
 *   KVM_BRIDGE_EDID_1080P30     1080p30 を優先
 *   KVM_BRIDGE_EDID_FULL_16BPP  1080p25 を優先 */
void kvm_bridge_edid_build(kvm_bridge_edid_profile_t profile, const kvm_bridge_edid_id_t *id,
                           uint8_t out[KVM_BRIDGE_EDID_LEN], const char **what)
{
    (void)id;
    const bool p25 = profile == KVM_BRIDGE_EDID_FULL_16BPP;
    memcpy(out, p25 ? edid_1080p25 : edid_1080p30, KVM_BRIDGE_EDID_LEN);
    if (what) {
        *what = p25 ? "1080p25 preferred" : "1080p30 preferred";
    }
}

bool kvm_bridge_timings_valid(const kvm_bridge_timings_t *t)
{
    return t && t->tmds && t->sync && t->hact >= 320u && t->vact >= 200u && t->htotal > t->hact &&
           t->vtotal > t->vact;
}
