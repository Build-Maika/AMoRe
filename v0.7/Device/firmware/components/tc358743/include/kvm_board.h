/*
 * SPDX-License-Identifier: Apache-2.0
 * ESP-KVM の tc358743.c が使う基板の値（AMoRe の Kconfig から）。
 */
#pragma once

#include "sdkconfig.h"

#define KVM_BOARD_MIPI_LANE_MBPS CONFIG_AMORE_MIPI_LANE_MBPS
#define KVM_BOARD_TC358743_REFCLK_HZ ((unsigned)CONFIG_AMORE_TC358743_REFCLK_HZ)
