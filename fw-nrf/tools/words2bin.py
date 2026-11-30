#!/usr/bin/env python3
"""Convert `probe-rs read --format simple-hex b32 ...` output to a binary image.

Usage (run as `python3 -I words2bin.py`):

    words2bin.py --words N [--out FILE] [INPUT]
    words2bin.py --verify-manifest DIR
    words2bin.py --make-manifest DIR NAME...

The first form reads whitespace-separated 32-bit hex words (`DEADBEEF` or `0xDEADBEEF`, exactly
eight digits) from INPUT or stdin and requires exactly N of them. Each word is stored little
endian, which is memory order for a b32 read on a Cortex-M. With `--out` the image is written
with mode 600 (it may hold private keys); the CRC32 of the image is printed on stdout as eight
lowercase hex digits.

The second form checks `DIR/.crc` (lines `<sha256 hex> <size> <name>`) against the files in DIR.
Only lfs.bin, bond.bin, full.bin, stock.hex and board.txt may be listed; lfs.bin is required; lfs.bin,
bond.bin and full.bin must have exactly their window sizes (so a restore can never reach UICR).
Files are opened without following symlinks and must be regular files. The third form writes the
manifest from the named files (mode 600). If board.txt is listed it must name the board
xiao-nrf54l15 and the chip nrf54l15; a board.txt the manifest does not list is refused; a backup
without one is a legacy xiao-nrf54l15 backup. Exit status: 0 ok, 1 failed check or bad input,
2 usage.
"""

import hashlib
import os
import re
import stat
import struct
import sys
import zlib

WORD_RE = re.compile(r"(?:0[xX])?([0-9a-fA-F]{8})")
MANIFEST = ".crc"
REQUIRED = "lfs.bin"
# name -> exact size (None: any). Sizes are the RRAM windows: /lfs 0x14E000+0x17000, bond store
# 0x14A000+0x4000, full dump 0x0..0x165000.
KNOWN = {"lfs.bin": 0x17000, "bond.bin": 0x4000, "full.bin": 0x165000, "stock.hex": None, "board.txt": None}


class ToolError(Exception):
    """A failed check or unusable input (exit status 1)."""


def words_to_bytes(text, expected):
    """Parse `text` into little-endian bytes; exactly `expected` words are required."""
    tokens = text.split()
    if len(tokens) != expected:
        raise ToolError(f"expected {expected} words, got {len(tokens)}")
    out = bytearray()
    for i, tok in enumerate(tokens):
        m = WORD_RE.fullmatch(tok)
        if m is None:
            raise ToolError(f"word {i}: not a 32-bit hex word")
        out += struct.pack("<I", int(m.group(1), 16))
    return bytes(out)


def crc32(data):
    return zlib.crc32(data) & 0xFFFFFFFF


def write_private(path, data):
    """Create `path` (mode 600) exclusively; refuses an existing file or a symlink."""
    fd = os.open(
        path,
        os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW,
        0o600,
    )
    try:
        os.fchmod(fd, 0o600)
        view = memoryview(data)
        while view:
            view = view[os.write(fd, view):]
    finally:
        os.close(fd)


def read_regular(path):
    """Read a regular file without following a symlink at `path`."""
    try:
        fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW)
    except OSError as e:
        raise ToolError(f"cannot open {path}: {e}") from e
    with os.fdopen(fd, "rb") as f:
        if not stat.S_ISREG(os.fstat(f.fileno()).st_mode):
            raise ToolError(f"{path}: not a regular file")
        return f.read()


def parse_manifest(text):
    """Return [(sha256, size, name)] for known names with their window sizes."""
    entries = []
    seen = set()
    for n, line in enumerate(text.splitlines(), 1):
        if not line.strip():
            continue
        parts = line.split()
        if len(parts) != 3:
            raise ToolError(f"{MANIFEST} line {n}: expected '<sha256> <size> <name>'")
        sha, size_s, name = parts
        if not re.fullmatch(r"[0-9a-f]{64}", sha) or not size_s.isdigit():
            raise ToolError(f"{MANIFEST} line {n}: bad digest or size")
        if name not in KNOWN or name in seen:
            raise ToolError(f"{MANIFEST} line {n}: bad or repeated file name")
        if KNOWN[name] is not None and int(size_s) != KNOWN[name]:
            raise ToolError(f"{MANIFEST} line {n}: {name} must be {KNOWN[name]} bytes")
        seen.add(name)
        entries.append((sha, int(size_s), name))
    return entries


BOARD_FILE = "board.txt"
BOARD = "xiao-nrf54l15"
CHIP = "nrf54l15"


def check_board(directory, listed):
    '''Refuse a backup made for another board. `listed` is the set of manifest names.

    A backup without board.txt is a legacy xiao-nrf54l15 backup (the scripts write none). A
    board.txt the manifest does not list is not trusted.
    '''
    path = os.path.join(directory, BOARD_FILE)
    if BOARD_FILE not in listed:
        if os.path.lexists(path):
            raise ToolError(f"{BOARD_FILE} is not in the manifest; refusing")
        return
    try:
        text = read_regular(path).decode("ascii")
    except UnicodeDecodeError as e:
        raise ToolError(f"{BOARD_FILE}: not ASCII") from e
    keys = {}
    for line in text.splitlines():
        if not line:
            continue
        key, eq, value = line.partition("=")
        if not eq or key not in ("format", "board", "chip", "source") or key in keys:
            raise ToolError(f"{BOARD_FILE}: bad line")
        keys[key] = value
    if keys.get("format") != "1" or set(keys) != {"format", "board", "chip", "source"}:
        raise ToolError(f"{BOARD_FILE}: unsupported format or missing key")
    if keys["board"] != BOARD or keys["chip"].lower() != CHIP:
        raise ToolError(
            f"backup is for board {keys['board']!r} ({keys['chip']!r}), not {BOARD}; refusing"
        )


def verify_manifest(directory):
    """Raise ToolError unless `directory/.crc` exists and every listed file matches it."""
    path = os.path.join(directory, MANIFEST)
    try:
        entries = parse_manifest(read_regular(path).decode("ascii"))
    except UnicodeDecodeError as e:
        raise ToolError(f"{path}: not ASCII") from e
    if REQUIRED not in {name for _, _, name in entries}:
        raise ToolError(f"{MANIFEST} has no {REQUIRED} entry")
    for sha, size, name in entries:
        data = read_regular(os.path.join(directory, name))
        if len(data) != size:
            raise ToolError(f"{name}: size {len(data)}, manifest says {size}")
        if hashlib.sha256(data).hexdigest() != sha:
            raise ToolError(f"{name}: SHA-256 mismatch")
    check_board(directory, {name for _, _, name in entries})


def make_manifest(directory, names):
    """Write `directory/.crc` (mode 600) for the named files."""
    if REQUIRED not in names:
        raise ToolError(f"{REQUIRED} must be listed")
    lines = []
    for name in names:
        if name not in KNOWN:
            raise ToolError(f"{name}: not a manifest file name")
        data = read_regular(os.path.join(directory, name))
        if KNOWN[name] is not None and len(data) != KNOWN[name]:
            raise ToolError(f"{name}: must be {KNOWN[name]} bytes, is {len(data)}")
        lines.append(f"{hashlib.sha256(data).hexdigest()} {len(data)} {name}\n")
    tmp = os.path.join(directory, MANIFEST + ".new")
    try:
        os.unlink(tmp)
    except FileNotFoundError:
        pass
    try:
        write_private(tmp, "".join(lines).encode("ascii"))
        os.replace(tmp, os.path.join(directory, MANIFEST))
    except OSError as e:
        raise ToolError(f"cannot write manifest: {e}") from e


def main(argv):
    args = list(argv)
    try:
        if len(args) == 2 and args[0] == "--verify-manifest":
            verify_manifest(args[1])
            return 0
        if len(args) >= 3 and args[0] == "--make-manifest":
            make_manifest(args[1], args[2:])
            return 0
        words = out = src = None
        while args:
            a = args.pop(0)
            if a == "--words" and args:
                words = int(args.pop(0))
            elif a == "--out" and args:
                out = args.pop(0)
            elif not a.startswith("-") and src is None:
                src = a
            else:
                raise ValueError(a)
        if words is None or words < 0:
            raise ValueError("--words")
    except ValueError:
        sys.stderr.write(__doc__)
        return 2
    except ToolError as e:
        sys.stderr.write(f"words2bin: {e}\n")
        return 1
    try:
        if src is None:
            text = sys.stdin.read()
        else:
            with open(src, encoding="ascii") as f:
                text = f.read()
        data = words_to_bytes(text, words)
        if out is not None:
            write_private(out, data)
    except (ToolError, OSError, UnicodeDecodeError) as e:
        sys.stderr.write(f"words2bin: {e}\n")
        return 1
    sys.stdout.write(f"{crc32(data):08x}\n")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
