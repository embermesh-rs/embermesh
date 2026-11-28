"""Checks a UF2 image: family, first block address, and that no block
reaches the bond store / ZephCore /lfs / bootloader (>= 0xD0000).

usage: python3 -I check_uf2.py FILE.uf2 EXPECTED_BASE
"""
import struct
import sys

MAGIC0, MAGIC1, MAGIC_END = 0x0A324655, 0x9E5D5157, 0x0AB16F30
FAMILY_NRF52840 = 0xADA52840
FLAG_FAMILY = 0x00002000
LIMIT = 0xD0000


def main(path, expected_base):
    data = open(path, "rb").read()
    if len(data) == 0 or len(data) % 512:
        sys.exit(f"{path}: size {len(data)} is not a multiple of 512")
    lo, hi, count = None, 0, 0
    for off in range(0, len(data), 512):
        blk = data[off:off + 512]
        m0, m1, flags, addr, size, seq, total, family = struct.unpack("<8I", blk[:32])
        (m_end,) = struct.unpack("<I", blk[508:512])
        if (m0, m1, m_end) != (MAGIC0, MAGIC1, MAGIC_END):
            sys.exit(f"{path}: bad magic in block {off // 512}")
        if not flags & FLAG_FAMILY or family != FAMILY_NRF52840:
            sys.exit(f"{path}: block {seq} family 0x{family:08x}, want 0x{FAMILY_NRF52840:08x}")
        lo = addr if lo is None else min(lo, addr)
        hi = max(hi, addr + size)
        count += 1
    if lo != expected_base:
        sys.exit(f"{path}: lowest address 0x{lo:05x}, want 0x{expected_base:05x}")
    if hi > LIMIT:
        sys.exit(f"{path}: data reaches 0x{hi:05x}, must stay below 0x{LIMIT:05x}")
    print(f"{path}: OK  {count} blocks, 0x{lo:05x}..0x{hi:05x} ({hi - lo} bytes), family 0x{FAMILY_NRF52840:08x}")


if __name__ == "__main__":
    if len(sys.argv) != 3:
        sys.exit(__doc__)
    main(sys.argv[1], int(sys.argv[2], 0))
