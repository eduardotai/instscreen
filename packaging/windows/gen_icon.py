#!/usr/bin/env python3
"""Generate packaging/windows/instscreen.ico (no third-party deps)."""
from __future__ import annotations

import struct
import zlib
from pathlib import Path

# Brand tile from assets/icon.svg.
BG = (0x4F, 0x46, 0xE5, 0xFF)
FG = (0xFF, 0xFF, 0xFF, 0xFF)
EMPTY = (0, 0, 0, 0)


def png(width: int, height: int, rgba: bytes) -> bytes:
    def chunk(tag: bytes, data: bytes) -> bytes:
        crc = zlib.crc32(tag + data) & 0xFFFFFFFF
        return struct.pack(">I", len(data)) + tag + data + struct.pack(">I", crc)

    raw = bytearray()
    stride = width * 4
    for y in range(height):
        raw.append(0)
        raw.extend(rgba[y * stride : (y + 1) * stride])
    ihdr = struct.pack(">IIBBBBB", width, height, 8, 6, 0, 0, 0)
    return (
        b"\x89PNG\r\n\x1a\n"
        + chunk(b"IHDR", ihdr)
        + chunk(b"IDAT", zlib.compress(bytes(raw), 9))
        + chunk(b"IEND", b"")
    )


def rounded_rect(size: int) -> bytearray:
    px = bytearray(size * size * 4)
    # rx=14 on a 64px canvas.
    radius = max(1, round(14 * size / 64))

    def put(x: int, y: int, c: tuple[int, int, int, int]) -> None:
        i = (y * size + x) * 4
        px[i : i + 4] = bytes(c)

    r2 = radius * radius
    for y in range(size):
        for x in range(size):
            inside = True
            if x < radius and y < radius:
                dx, dy = radius - 1 - x, radius - 1 - y
                inside = dx * dx + dy * dy <= r2
            elif x >= size - radius and y < radius:
                dx, dy = x - (size - radius), radius - 1 - y
                inside = dx * dx + dy * dy <= r2
            elif x < radius and y >= size - radius:
                dx, dy = radius - 1 - x, y - (size - radius)
                inside = dx * dx + dy * dy <= r2
            elif x >= size - radius and y >= size - radius:
                dx, dy = x - (size - radius), y - (size - radius)
                inside = dx * dx + dy * dy <= r2
            put(x, y, BG if inside else EMPTY)

    # White "I" like the SVG wordmark.
    cx = size / 2
    bar_w = max(2, round(size * 0.12))
    serif = max(2, round(size * 0.28))
    top = max(1, round(size * 0.22))
    bot = size - 1 - top
    x0 = int(cx - bar_w / 2)
    x1 = x0 + bar_w
    sx0 = int(cx - serif / 2)
    sx1 = sx0 + serif
    for y in range(top, bot + 1):
        for x in range(x0, x1):
            put(x, y, FG)
    for y in range(top, min(top + bar_w, size)):
        for x in range(sx0, sx1):
            put(x, y, FG)
    for y in range(max(0, bot - bar_w + 1), bot + 1):
        for x in range(sx0, sx1):
            put(x, y, FG)
    return px


def ico(sizes: list[int]) -> bytes:
    images = []
    for s in sizes:
        images.append(png(s, s, bytes(rounded_rect(s))))
    offset = 6 + 16 * len(images)
    entries = bytearray()
    payload = bytearray()
    for s, data in zip(sizes, images):
        w = 0 if s >= 256 else s
        h = 0 if s >= 256 else s
        entries.extend(
            struct.pack("<BBBBHHII", w, h, 0, 0, 1, 32, len(data), offset)
        )
        payload.extend(data)
        offset += len(data)
    return struct.pack("<HHH", 0, 1, len(images)) + bytes(entries) + bytes(payload)


def main() -> None:
    dest = Path(__file__).with_name("instscreen.ico")
    dest.write_bytes(ico([16, 32, 48, 256]))
    print(f"wrote {dest} ({dest.stat().st_size} bytes)")


if __name__ == "__main__":
    main()
