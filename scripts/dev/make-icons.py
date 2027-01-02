"""Generates the tray icon of DefinerC (crates/definerc/assets/tray.ico).

The shape is the concentric circle Windows 10 shows while an application is
using location: a white ring around a white dot, with a transparent gap between
them. A thin dark rim around both shapes keeps it legible on a light taskbar; on
a dark taskbar it blends into the background, leaving just the white target.

Usage: python scripts/dev/make-icons.py
"""
import struct
import sys
from pathlib import Path

SIZES = (16, 20, 24, 32, 40, 48, 64)
WHITE = (0xF5, 0xF5, 0xF5)
RIM = (0x20, 0x20, 0x20)


def inside(x, y, cx, cy, r):
    return (x - cx) ** 2 + (y - cy) ** 2 <= r * r


def color_at(x, y, size):
    """Colour of point (x, y) in a picture of `size` pixels, or None outside."""
    c = (size - 1) / 2
    r = ((x - c) ** 2 + (y - c) ** 2) ** 0.5 / size
    if r <= 0.225:
        return WHITE
    if r <= 0.250:
        return RIM
    if 0.375 <= r <= 0.450:
        return WHITE
    if 0.450 < r <= 0.470:
        return RIM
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
