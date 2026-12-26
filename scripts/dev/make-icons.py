"""Generates the tray icon of DefinerC (crates/definerc/assets/tray.ico).

The picture is a camera lens: a light outer ring, a dark body and a light-red
centre dot (the same dot the HUD shows while a camera is in use). Three tones so
that it is visible on both the dark and the light taskbar.

Usage: python scripts/dev/make-icons.py
"""
import math
import struct
import sys
from pathlib import Path

SIZES = (16, 20, 24, 32, 40, 48, 64)
LIGHT = (0xEA, 0xEA, 0xEA)
DARK = (0x21, 0x21, 0x21)
RED = (0xF2, 0x8B, 0x82)


def inside(x, y, cx, cy, r):
    return (x - cx) ** 2 + (y - cy) ** 2 <= r * r


def color_at(x, y, size):
    """Colour of point (x, y) in a picture of `size` pixels, or None outside."""
    c = (size - 1) / 2
    r_outer, r_dark, r_dot = 0.475 * size, 0.365 * size, 0.17 * size
    if inside(x, y, c, c, r_dot):
        return RED
    if inside(x, y, c, c, r_dark):
        return DARK
    if inside(x, y, c, c, r_outer):
        return LIGHT
    return None


def render(size, samples=4):
    """Anti-aliased BGRA rows, top-down."""
    rows = []
    for py in range(size):
        row = bytearray()
        for px in range(size):
            r = g = b = a = 0
            for sy in range(samples):
                for sx in range(samples):
                    x = px + (sx + 0.5) / samples
                    y = py + (sy + 0.5) / samples
                    c = color_at(x, y, size)
                    if c:
                        r += c[0]
                        g += c[1]
                        b += c[2]
                        a += 255
            n = samples * samples
            if a:
                # Straight alpha as stored in .ico: `a` is 255 per covered sample, so
                # this divides each colour sum by the number of covered samples.
                r, g, b = r * 255 // a, g * 255 // a, b * 255 // a
                a //= n
            row += bytes((b & 255, g & 255, r & 255, a & 255))
        rows.append(bytes(row))
    return rows


def image(size):
    """One icon directory entry's image: BITMAPINFOHEADER, XOR (bottom-up) and AND mask."""
    rows = render(size)
    mask_row = ((size + 31) // 32) * 4
    xor = b"".join(reversed(rows))
    mask = bytes(mask_row * size)
    header = struct.pack(
        "<IiiHHIIiiII",
        40, size, size * 2, 1, 32, 0, len(xor) + len(mask), 0, 0, 0, 0,
    )
    return header + xor + mask


def build():
    images = [(s, image(s)) for s in SIZES]
    offset = 6 + 16 * len(images)
    entries = b""
    data = b""
    for size, blob in images:
        entries += struct.pack("<BBBBHHII", size % 256, size % 256, 0, 0, 1, 32, len(blob), offset)
        offset += len(blob)
        data += blob
    return struct.pack("<HHH", 0, 1, len(images)) + entries + data


def main():
    repo = Path(__file__).resolve().parents[2]
    out = repo / "crates" / "definerc" / "assets" / "tray.ico"
    out.parent.mkdir(parents=True, exist_ok=True)
    blob = build()
    out.write_bytes(blob)
    print(f"wrote {out} ({len(blob)} bytes, sizes {', '.join(map(str, SIZES))})")


if __name__ == "__main__":
    sys.exit(main())
