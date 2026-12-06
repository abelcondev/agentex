#!/usr/bin/env python3
"""Draws the 1024x1024 app icon (crates/agentex-app/assets/icon.png) with the
standard library only: a dark rounded square with a `>_` prompt."""
import math, struct, sys, zlib

N = 1024
SS = 2  # supersampling per axis
INSET, RADIUS = 100, 185  # macOS icon grid: 824px body, ~22% corner radius

def rrect(x, y, x0, y0, x1, y1, r):
    cx, cy = (x0 + x1) / 2, (y0 + y1) / 2
    hx, hy = (x1 - x0) / 2 - r, (y1 - y0) / 2 - r
    dx, dy = max(abs(x - cx) - hx, 0), max(abs(y - cy) - hy, 0)
    return math.hypot(dx, dy) - r

def seg(x, y, ax, ay, bx, by):
    px, py, vx, vy = x - ax, y - ay, bx - ax, by - ay
    t = max(0, min(1, (px * vx + py * vy) / (vx * vx + vy * vy)))
    return math.hypot(px - vx * t, py - vy * t)

def shade(x, y):
    if rrect(x, y, INSET, INSET, N - INSET, N - INSET, RADIUS) > 0:
        return None
    t = (y - INSET) / (N - 2 * INSET)
    bg = (int(38 - 16 * t), int(42 - 18 * t), int(58 - 22 * t))
    w = 34  # half stroke width
    chevron = min(seg(x, y, 300, 370, 470, 512), seg(x, y, 470, 512, 300, 654))
    cursor = rrect(x, y, 530, 620, 730, 688, 30)
    if chevron <= w:
        return (122, 162, 247)
    if cursor <= 0:
        return (158, 206, 106)
    return bg

rows = []
for j in range(N):
    row = bytearray([0])
    for i in range(N):
        acc = [0, 0, 0, 0]
        for sj in range(SS):
            for si in range(SS):
                c = shade(i + (si + 0.5) / SS, j + (sj + 0.5) / SS)
                if c:
                    acc[0] += c[0]; acc[1] += c[1]; acc[2] += c[2]; acc[3] += 255
        n = SS * SS
        a = acc[3] // n
        cov = acc[3] // 255
        row += bytes([acc[0] // cov, acc[1] // cov, acc[2] // cov, a] if cov else [0, 0, 0, 0])
    rows.append(bytes(row))

def chunk(t, d):
    return struct.pack(">I", len(d)) + t + d + struct.pack(">I", zlib.crc32(t + d) & 0xFFFFFFFF)

png = b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", N, N, 8, 6, 0, 0, 0))
png += chunk(b"IDAT", zlib.compress(b"".join(rows), 9)) + chunk(b"IEND", b"")
open(sys.argv[1] if len(sys.argv) > 1 else "icon.png", "wb").write(png)
