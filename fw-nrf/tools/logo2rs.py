"""Converts the EmberMesh logo PNGs into the firmware's const data (fw-nrf/src/pure/logo_art.rs).

usage: python3 -I fw-nrf/tools/logo2rs.py [--check]

Without arguments it rewrites logo_art.rs; with --check it only compares and exits 1 if the
checked-in file differs (the tool tests run the same comparison).

Two images are made, both decoded by fw-nrf/src/pure/logo.rs:

- COLOUR, for the T1's TFT: embermesh-icon-64.png over a black background, at most 16 RGB565
  colours (black is index 0; the rest by median cut), as a stream of run bytes: palette index in
  the high nibble, run length minus one in the low nibble. Runs carry over from one row to the next.
- MONO, for the T-Echo's e-paper: embermesh-icon-mono-256.png scaled to 128x128 by area average over
  white paper, a pixel is ink when it is darker than halfway between the flame and the paper.
  Stored as run lengths (one byte each) alternating paper and ink, paper first; a run longer than
  255 is 255, 0, rest. Runs carry over from one row to the next.

Each image also gets the CRC-32 of its source pixels (after quantising), so the Rust host tests
check the decoder against the source and not only against this encoder.

Standard library only: the PNGs are 8-bit RGBA, non-interlaced, which is all this reader takes.
"""

import struct
import sys
import zlib
from pathlib import Path

TOOLS = Path(__file__).resolve().parent
REPO = TOOLS.parent.parent
PNG_DIR = REPO / "assets" / "logo" / "png"
COLOUR_PNG = PNG_DIR / "embermesh-icon-64.png"
MONO_PNG = PNG_DIR / "embermesh-icon-mono-256.png"
MONO_SIZE = 128
OUT = TOOLS.parent / "src" / "pure" / "logo_art.rs"
PALETTE_MAX = 16


# ---------------------------------------------------------------- PNG

def read_png(path):
    """Returns (width, height, rows) with rows a list of bytes, 4 bytes (RGBA) per pixel."""
    data = Path(path).read_bytes()
    if data[:8] != b"\x89PNG\r\n\x1a\n":
        raise ValueError(f"{path}: not a PNG")
    pos, idat, hdr = 8, b"", None
    while pos < len(data):
        (length,) = struct.unpack(">I", data[pos:pos + 4])
        kind = data[pos + 4:pos + 8]
        body = data[pos + 8:pos + 8 + length]
        pos += 12 + length
        if kind == b"IHDR":
            hdr = struct.unpack(">IIBBBBB", body)
        elif kind == b"IDAT":
            idat += body
        elif kind == b"IEND":
            break
    if hdr is None:
        raise ValueError(f"{path}: no IHDR")
    w, h, depth, ctype, _, _, interlace = hdr
    if (depth, ctype, interlace) != (8, 6, 0):
        raise ValueError(f"{path}: only 8-bit RGBA, non-interlaced PNGs are supported")
    raw = zlib.decompress(idat)
    stride, bpp = w * 4, 4
    rows, prev = [], bytes(stride)
    for y in range(h):
        off = y * (stride + 1)
        ftype, line = raw[off], bytearray(raw[off + 1:off + 1 + stride])
        for i in range(stride):
            a = line[i - bpp] if i >= bpp else 0
            b = prev[i]
            c = prev[i - bpp] if i >= bpp else 0
            if ftype == 1:
                line[i] = (line[i] + a) & 0xFF
            elif ftype == 2:
                line[i] = (line[i] + b) & 0xFF
            elif ftype == 3:
                line[i] = (line[i] + (a + b) // 2) & 0xFF
            elif ftype == 4:
                p = a + b - c
                pa, pb, pc = abs(p - a), abs(p - b), abs(p - c)
                pred = a if pa <= pb and pa <= pc else (b if pb <= pc else c)
                line[i] = (line[i] + pred) & 0xFF
            elif ftype != 0:
                raise ValueError(f"{path}: bad filter {ftype}")
        rows.append(bytes(line))
        prev = line
    return w, h, rows


# ---------------------------------------------------------------- colour (RGB565, <= 16 colours)

def over_black(rows, w):
    """RGB888 tuples, row major, of the image composited over black."""
    out = []
    for row in rows:
        for x in range(w):
            r, g, b, a = row[4 * x:4 * x + 4]
            out.append(((r * a + 127) // 255, (g * a + 127) // 255, (b * a + 127) // 255))
    return out


def median_cut(colours, n):
    """Up to n representative colours of `colours` (a dict colour -> count), deterministic."""
    boxes = [sorted(colours.items())]
    while len(boxes) < n:
        # Split the box with the widest channel range (ties: the first such box).
        best, best_range, best_ch = None, 0, 0
        for i, box in enumerate(boxes):
            if len(box) < 2:
                continue
            for ch in range(3):
                vals = [c[ch] for c, _ in box]
                rng = max(vals) - min(vals)
                if rng > best_range:
                    best, best_range, best_ch = i, rng, ch
        if best is None:
            break
        box = sorted(boxes.pop(best), key=lambda e: (e[0][best_ch], e[0]))
        total = sum(cnt for _, cnt in box)
        acc, cut = 0, 1
        for j, (_, cnt) in enumerate(box):
            acc += cnt
            if acc * 2 >= total:
                cut = min(max(j + 1, 1), len(box) - 1)
                break
        boxes[best:best] = [box[:cut], box[cut:]]
    reps = []
    for box in boxes:
        total = sum(cnt for _, cnt in box)
        reps.append(tuple((sum(c[ch] * cnt for c, cnt in box) + total // 2) // total for ch in range(3)))
    return reps


def rgb565(c):
    r, g, b = c
    return ((r * 31 + 127) // 255) << 11 | ((g * 63 + 127) // 255) << 5 | ((b * 31 + 127) // 255)


def quantise(pixels):
    """(palette of RGB565 values, index per pixel). Black stays exact so the icon's box does not
    show on the black screen."""
    counts = {}
    for p in pixels:
        if p != (0, 0, 0):
            counts[p] = counts.get(p, 0) + 1
    reps = median_cut(counts, PALETTE_MAX - 1)
    palette_rgb = [(0, 0, 0)] + reps
    index = []
    cache = {}
    for p in pixels:
        if p not in cache:
            cache[p] = min(
                range(len(palette_rgb)),
                key=lambda i: sum((p[ch] - palette_rgb[i][ch]) ** 2 for ch in range(3)),
            )
        index.append(cache[p])
    return [rgb565(c) for c in palette_rgb], index


def encode_rle4(index):
    """Run bytes: palette index << 4 | (run - 1), runs of 1..=16."""
    out, i = bytearray(), 0
    while i < len(index):
        v, run = index[i], 1
        while i + run < len(index) and index[i + run] == v and run < 16:
            run += 1
        out.append(v << 4 | (run - 1))
        i += run
    return bytes(out)


def decode_rle4(data):
    out = []
    for byte in data:
        out += [byte >> 4] * ((byte & 0x0F) + 1)
    return out


# ---------------------------------------------------------------- mono (1 bit)

def area_resample_luma(rows, w, h, size):
    """Luminance (0..255 * w*h scale) of the image over white, area-averaged to size x size.

    Returns integers on a common scale: 255 * w * h is white paper."""
    lum = []
    for row in rows:
        line = []
        for x in range(w):
            r, g, b, a = row[4 * x:4 * x + 4]
            y = (299 * r + 587 * g + 114 * b) // 1000
            line.append((y * a + 255 * (255 - a)) // 255)
        lum.append(line)

    def spans(n_src, n_dst):
        # Destination pixel d covers [d*n_src, (d+1)*n_src) and source pixel s covers
        # [s*n_dst, (s+1)*n_dst), both in units of 1/(n_src*n_dst) of the image: integer overlaps.
        out = []
        for d in range(n_dst):
            lo, hi = d * n_src, (d + 1) * n_src
            parts = []
            for s in range(lo // n_dst, min(n_src, (hi + n_dst - 1) // n_dst)):
                ov = min(hi, (s + 1) * n_dst) - max(lo, s * n_dst)
                if ov > 0:
                    parts.append((s, ov))
            out.append(parts)
        return out

    xs, ys = spans(w, size), spans(h, size)
    return [
        [sum(lum[sy][sx] * wy * wx for sy, wy in ys[dy] for sx, wx in xs[dx]) for dx in range(size)]
        for dy in range(size)
    ]


def mono_bits(rows, w, h, size):
    """1 = ink, row major. A pixel is ink when darker than halfway between the flame and paper."""
    acc = area_resample_luma(rows, w, h, size)
    flame = min(
        (299 * row[4 * x] + 587 * row[4 * x + 1] + 114 * row[4 * x + 2]) // 1000
        for row in rows
        for x in range(w)
        if row[4 * x + 3] == 255
    )
    threshold = (flame + 255) * w * h // 2
    return [1 if v < threshold else 0 for line in acc for v in line]


def encode_mono(bits):
    """Run lengths alternating paper (0) and ink (1), paper first; 255, 0, ... continues a run."""
    out, i, colour = bytearray(), 0, 0
    while i < len(bits):
        run = 0
        while i + run < len(bits) and bits[i + run] == colour:
            run += 1
        i += run
        while run > 255:
            out += bytes([255, 0])
            run -= 255
        out.append(run)
        colour ^= 1
    return bytes(out)


def decode_mono(data):
    out, colour = [], 0
    for run in data:
        out += [colour] * run
        colour ^= 1
    return out


def pack_rows(bits, w):
    """MSB-first bytes, rows padded to whole bytes."""
    out = bytearray()
    for y in range(len(bits) // w):
        row = bits[y * w:(y + 1) * w]
        for x in range(0, w, 8):
            byte = 0
            for k, b in enumerate(row[x:x + 8]):
                byte |= b << (7 - k)
            out.append(byte)
    return bytes(out)


# ---------------------------------------------------------------- Rust output

def rust_bytes(data, indent="        "):
    lines, line = [], ""
    for b in data:
        item = f"0x{b:02X}, "
        if len(indent) + len(line) + len(item) > 100:
            lines.append(indent + line.rstrip())
            line = ""
        line += item
    if line:
        lines.append(indent + line.rstrip())
    return "\n".join(lines)


def build():
    """Returns (colour, mono) as dicts with the source pixels and the encodings."""
    w, h, rows = read_png(COLOUR_PNG)
    palette, index = quantise(over_black(rows, w))
    pixels = b"".join(palette[i].to_bytes(2, "big") for i in index)
    colour = {"w": w, "h": h, "palette": palette, "index": index, "pixels": pixels,
              "data": encode_rle4(index)}
    mw, mh, mrows = read_png(MONO_PNG)
    bits = mono_bits(mrows, mw, mh, MONO_SIZE)
    mono = {"w": MONO_SIZE, "h": MONO_SIZE, "bits": bits, "packed": pack_rows(bits, MONO_SIZE),
            "data": encode_mono(bits)}
    return colour, mono


def generate():
    colour, mono = build()
    pal = ", ".join(f"0x{c:04X}" for c in colour["palette"])
    ccrc = zlib.crc32(colour["pixels"])
    mcrc = zlib.crc32(mono["packed"])
    return f"""//! The EmberMesh logo as const data, generated by `fw-nrf/tools/logo2rs.py` from
//! `assets/logo/png/{COLOUR_PNG.name}` and `assets/logo/png/{MONO_PNG.name}`.
//!
//! Do not edit: run `python3 -I fw-nrf/tools/logo2rs.py` to regenerate (the tool tests fail when
//! this file is stale).

use super::logo::{{Mono, Paletted}};

/// The colour icon for the TFT, {colour["w"]}x{colour["h"]} over black ({len(colour["data"])} run bytes).
pub const COLOUR: Paletted<'static> = Paletted {{
    width: {colour["w"]},
    height: {colour["h"]},
    palette: &[{pal}],
    runs: &[
{rust_bytes(colour["data"])}
    ],
}};

/// CRC-32 of the source pixels of [`COLOUR`], big-endian RGB565, row major.
pub const COLOUR_CRC32: u32 = 0x{ccrc:08X};

/// The single colour icon for the e-paper, {mono["w"]}x{mono["h"]}, ink on paper ({len(mono["data"])} run bytes).
pub const MONO: Mono<'static> = Mono {{
    width: {mono["w"]},
    height: {mono["h"]},
    runs: &[
{rust_bytes(mono["data"])}
    ],
}};

/// CRC-32 of the source pixels of [`MONO`], rows packed MSB first (set = ink), padded to bytes.
pub const MONO_CRC32: u32 = 0x{mcrc:08X};
"""


def main(argv):
    if argv not in ([], ["--check"]):
        sys.exit(__doc__)
    text = generate()
    if argv == ["--check"]:
        if not OUT.exists() or OUT.read_text() != text:
            sys.exit(f"{OUT} is stale: run python3 -I fw-nrf/tools/logo2rs.py")
        print(f"{OUT}: up to date")
        return
    OUT.write_text(text)
    print(f"wrote {OUT}")


if __name__ == "__main__":
    main(sys.argv[1:])
