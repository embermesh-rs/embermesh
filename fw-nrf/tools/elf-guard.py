#!/usr/bin/env python3
"""Refuse an nRF54L15 image that could write outside the app window (P7 I10, risk R14).

Usage (run as `python3 -I elf-guard.py`):

    elf-guard.py <elf>        32-bit little-endian ELF
    elf-guard.py --hex <hex>  Intel HEX restore image (data records only)

ELF mode exits non-zero if
  - any file-backed PT_LOAD segment (what a flasher writes) lies outside [APP_START, APP_END);
  - any SHF_ALLOC section with a flash address lies outside [APP_START, APP_END);
  - any section at all (allocated or not) lies in UICR (0x00FFD000..0x00FFE000), or at or above
    BOND_START and below RAM.
HEX mode exits non-zero if any data byte lies in UICR or at or above RESTORE_END (the bond
store), and treats a malformed address-extension record as unreadable input.

Nothing here ever makes the image acceptable by editing it. Exit status: 0 ok, 1 refused,
2 unreadable or unsupported input.
"""

import struct
import sys

APP_START = 0x0000_0000
APP_END = 0x0014_A000  # = BOND_START
BOND_START = 0x0014_A000
# A restore image must stay below the bond store: bond and /lfs come from their own backups.
RESTORE_END = BOND_START
UICR_START = 0x00FF_D000
UICR_END = 0x00FF_E000
RAM_START = 0x2000_0000

PT_LOAD = 1
EM_ARM = 40
SHT_NULL = 0
SHT_NOBITS = 8
SHF_ALLOC = 0x2


class GuardError(Exception):
    """Unreadable or unsupported input (exit status 2)."""


def overlaps(a_start, a_end, b_start, b_end):
    return a_start < b_end and b_start < a_end


def _unpack(fmt, data, off):
    try:
        return struct.unpack_from(fmt, data, off)
    except struct.error as e:
        raise GuardError("truncated ELF") from e


def check_elf(data):
    """Return a list of violation strings for the ELF image `data`."""
    if data[:4] != b"\x7fELF":
        raise GuardError("not an ELF file")
    if data[4] != 1 or data[5] != 1:
        raise GuardError("only 32-bit little-endian ELF is supported")
    (e_machine,) = _unpack("<H", data, 0x12)
    if e_machine != EM_ARM:
        raise GuardError(f"e_machine {e_machine}, expected {EM_ARM} (ARM)")
    (phoff, shoff) = _unpack("<II", data, 0x1C)
    (phentsize, phnum, shentsize, shnum, shstrndx) = _unpack("<HHHHH", data, 0x2A)
    # Extended counts (PN_XNUM, e_shnum 0 with a table, SHN_XINDEX) are not supported: refuse
    # rather than check fewer sections than the file has.
    if phnum == 0xFFFF or shstrndx == 0xFFFF or (shnum == 0 and shoff != 0):
        raise GuardError("extended ELF header counts are not supported")
    bad = []

    for i in range(phnum):
        (p_type, _off, _vaddr, paddr, filesz, _memsz, _flags, _al) = _unpack(
            "<IIIIIIII", data, phoff + i * phentsize
        )
        if p_type == PT_LOAD and filesz > 0:
            end = paddr + filesz
            if paddr < APP_START or end > APP_END:
                bad.append(f"segment {i}: load {paddr:#x}..{end:#x} outside the app window")
            if overlaps(paddr, end, UICR_START, UICR_END):
                bad.append(f"segment {i}: load {paddr:#x}..{end:#x} touches UICR")

    names = _section_names(data, shoff, shentsize, shnum, shstrndx)
    for i in range(shnum):
        (n_off, s_type, flags, addr, _off, size, *_rest) = _unpack(
            "<IIIIIIIIII", data, shoff + i * shentsize
        )
        if s_type == SHT_NULL or size == 0:
            continue
        name = names.get(n_off, f"#{i}")
        alloc = bool(flags & SHF_ALLOC)
        # A non-allocated section (debug info) has no memory extent: only its address counts.
        end = addr + size if alloc else addr + 1
        if overlaps(addr, end, UICR_START, UICR_END):
            bad.append(f"section {name}: {addr:#x}..{end:#x} touches UICR")
        elif addr < RAM_START and alloc and (addr < APP_START or end > APP_END):
            bad.append(f"section {name}: {addr:#x}..{end:#x} outside the app window")
        elif addr < RAM_START and not alloc and addr >= BOND_START:
            bad.append(f"section {name}: {addr:#x} at or above BOND_START")
    return bad


def _section_names(data, shoff, shentsize, shnum, shstrndx):
    names = {}
    if shstrndx == 0 or shstrndx >= shnum:
        return names
    (_n, _t, _f, _a, off, size, *_r) = _unpack(
        "<IIIIIIIIII", data, shoff + shstrndx * shentsize
    )
    table = data[off : off + size]
    for i in range(shnum):
        (n_off, *_r) = _unpack("<IIIIIIIIII", data, shoff + i * shentsize)
        end = table.find(b"\0", n_off)
        if 0 <= n_off < len(table) and end >= 0:
            names[n_off] = table[n_off:end].decode("ascii", "replace")
    return names


def check_hex(text):
    """Return violation strings for an Intel HEX image (data records only are inspected)."""
    bad = []
    base = 0
    for n, raw in enumerate(text.splitlines(), 1):
        line = raw.strip()
        if not line:
            continue
        if not line.startswith(":"):
            raise GuardError(f"line {n}: not an Intel HEX record")
        try:
            rec = bytes.fromhex(line[1:])
        except ValueError as e:
            raise GuardError(f"line {n}: bad hex") from e
        if len(rec) < 5 or rec[0] != len(rec) - 5 or sum(rec) & 0xFF:
            raise GuardError(f"line {n}: bad length or checksum")
        count, addr, kind = rec[0], (rec[1] << 8) | rec[2], rec[3]
        if kind == 0 and count:
            start = base + addr
            end = start + count
            if overlaps(start, end, UICR_START, UICR_END):
                bad.append(f"line {n}: data {start:#x}..{end:#x} touches UICR")
            elif end > RESTORE_END:
                bad.append(f"line {n}: data {start:#x}..{end:#x} above {RESTORE_END:#x}")
        elif kind in (2, 4):
            if count != 2:
                raise GuardError(f"line {n}: address record with length {count}")
            base = ((rec[4] << 8) | rec[5]) << (4 if kind == 2 else 16)
    return bad


def main(argv):
    if len(argv) == 1:
        mode, path = "elf", argv[0]
    elif len(argv) == 2 and argv[0] == "--hex":
        mode, path = "hex", argv[1]
    else:
        sys.stderr.write(__doc__)
        return 2
    try:
        if mode == "elf":
            with open(path, "rb") as f:
                bad = check_elf(f.read())
        else:
            with open(path, encoding="ascii") as f:
                bad = check_hex(f.read())
    except (GuardError, OSError, UnicodeDecodeError) as e:
        sys.stderr.write(f"elf-guard: {path}: {e}\n")
        return 2
    for line in bad:
        sys.stderr.write(f"elf-guard: REFUSED: {line}\n")
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
