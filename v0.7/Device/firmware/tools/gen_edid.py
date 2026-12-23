#!/usr/bin/env python3
"""カメラへ見せる EDID を作る（1080p30 優先・1080p25 優先の2種類）。

    python tools/gen_edid.py > components/tc358743/edid_data.h

もとは ESP-KVM の tools/gen_edid.py（Apache-2.0）。CSI 2 レーンで送れるのは 1080p30 までなので、
それを超える方式（1080p50/60・1080i）は載せない。24p・720p は、1080p25/30 を出せないカメラのために載せる。
"""


def dtd(clock_khz, hact, hbl, hfp, hsw, vact, vbl, vfp, vsw):
    px = clock_khz // 10
    return bytes([
        px & 0xFF, px >> 8,
        hact & 0xFF, hbl & 0xFF, ((hact >> 8) << 4) | (hbl >> 8),
        vact & 0xFF, vbl & 0xFF, ((vact >> 8) << 4) | (vbl >> 8),
        hfp & 0xFF, hsw & 0xFF, ((vfp & 0x0F) << 4) | (vsw & 0x0F),
        ((hfp >> 8) << 6) | ((hsw >> 8) << 4) | ((vfp >> 4) << 2) | (vsw >> 4),
        0, 0, 0, 0, 0, 0x1E,
    ])


# CEA-861 の VIC → 詳細タイミング
P30 = (34, dtd(74250, 1920, 280, 88, 44, 1080, 45, 4, 5))
P25 = (33, dtd(74250, 1920, 720, 528, 44, 1080, 45, 4, 5))
P24 = 32
P720_60, P720_50, P480_60, VGA = 4, 19, 3, 1


def checksum(block):
    return bytes(block) + bytes([-sum(block) & 0xFF])


def edid(first, second):
    # 製造者 "AMR"、名前 "AMoRe HDMI"
    mfr = ((ord("A") - 64) << 10) | ((ord("M") - 64) << 5) | (ord("R") - 64)
    name = b"\x00\x00\x00\xfc\x00" + b"AMoRe HDMI\n".ljust(13, b" ")
    # 垂直 24〜61Hz、水平 15〜70kHz、最大 80MHz
    limits = b"\x00\x00\x00\xfd\x00" + bytes([24, 61, 15, 70, 8, 0x00, 0x0A]) + b" " * 6
    base = (
        b"\x00\xff\xff\xff\xff\xff\xff\x00"
        + mfr.to_bytes(2, "big") + b"\x07\x00" + b"\x01\x00\x00\x00"
        + bytes([1, 36, 1, 3])          # 2026年、EDID 1.3
        + bytes([0x80, 0xA0, 0x5A, 0x78, 0x0A])
        + bytes([0x0D, 0xC9, 0xA0, 0x57, 0x47, 0x98, 0x27, 0x12, 0x48, 0x4C])
        + bytes([0x20, 0x00, 0x00])     # 640x480@60
        + b"\x01\x01" * 8
        + first[1] + second[1] + name + limits
        + bytes([1])
    )
    assert len(base) == 127
    video = [first[0] | 0x80, second[0], P24, P720_60, P720_50, P480_60, VGA]
    data = (
        bytes([0x40 | len(video)]) + bytes(video)
        + bytes([0x23, 0x09, 0x07, 0x01])        # LPCM 2ch 32/44.1/48kHz 16bit
        + bytes([0x83, 0x01, 0x00, 0x00])        # スピーカー L/R
        + bytes([0x65, 0x03, 0x0C, 0x00, 0x10, 0x00])  # HDMI
    )
    ext = bytes([0x02, 0x03, 4 + len(data), 0x71]) + data + first[1] + second[1]
    ext = ext.ljust(127, b"\x00")
    return checksum(base) + checksum(ext)


def main():
    print("/* tools/gen_edid.py が作る。手で編集しない。 */")
    print("#pragma once\n#include <stdint.h>\n")
    for name, data in (("edid_1080p30", edid(P30, P25)), ("edid_1080p25", edid(P25, P30))):
        assert len(data) == 256 and all(sum(data[i:i + 128]) % 256 == 0 for i in (0, 128))
        print(f"static const uint8_t {name}[256] = {{")
        for i in range(0, 256, 12):
            print("    " + " ".join(f"0x{b:02x}," for b in data[i:i + 12]))
        print("};\n")


main()
