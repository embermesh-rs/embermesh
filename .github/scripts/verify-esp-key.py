#!/usr/bin/env python3
"""Check that ESP32-S3 release files carry the release OTA key, built as a release flavour.

    python3 -I .github/scripts/verify-esp-key.py <public key, 64 hex digits> <file>...

Each file (an app .bin, a -merged.bin or a .ota) must hold the marker "EMOTAPK1" exactly once,
followed by the 32-byte public key and the flavour byte (0 = release, 1 = bench). Exit status 1 on
the first file whose key differs from the expected one, whose flavour is not release, or that has
no single block. The same rule as find_key_block in embermesh/src/ota_image.rs.
"""
import sys

MARKER = b"EMOTAPK1"
BLOCK_LEN = 41  # marker, 32 key bytes, flavour byte
FLAVOUR_RELEASE = 0


def block_of(data: bytes) -> bytes:
    """The 41-byte key block, or raise ValueError."""
    hits = []
    i = data.find(MARKER)
    while i != -1:
        hits.append(i)
        i = data.find(MARKER, i + 1)  # overlapping hits count, as in the Rust check
    if not hits:
        raise ValueError("no OTA key block")
    if len(hits) > 1:
        raise ValueError(f"{len(hits)} OTA key blocks")
    block = data[hits[0] : hits[0] + BLOCK_LEN]
    if len(block) != BLOCK_LEN:
        raise ValueError("OTA key block truncated")
    return block


def main(argv: list[str]) -> int:
    if len(argv) < 3:
        print(__doc__, file=sys.stderr)
        return 2
    try:
        expected = bytes.fromhex(argv[1])
    except ValueError:
        expected = b""
    if len(expected) != 32 or expected == bytes(32):
        print("::error::the expected public key is not 64 hex digits, or is all zero")
        return 1
    bad = 0
    for path in argv[2:]:
        with open(path, "rb") as f:
            data = f.read()
        try:
            block = block_of(data)
        except ValueError as e:
            print(f"::error::{path}: {e}")
            bad += 1
            continue
        key, flavour = block[8:40], block[40]
        if key != expected:
            print(f"::error::{path}: built for another OTA key ({key.hex()})")
            bad += 1
        elif flavour != FLAVOUR_RELEASE:
            print(f"::error::{path}: flavour {flavour} is not a release image")
            bad += 1
        else:
            print(f"ok {path}: release key, release flavour")
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
