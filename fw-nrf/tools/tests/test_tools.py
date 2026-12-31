"""Tests for the nRF54 flashing tools. Run: python3 -I fw-nrf/tools/tests/test_tools.py

The shell tools run against a stub `probe-rs` (the PROBE_RS seam): no probe is ever touched.
"""

import importlib.util
import json
import os
import stat
import struct
import subprocess
import sys
import tempfile
import unittest
import zlib
from pathlib import Path

TOOLS = Path(__file__).resolve().parent.parent
PROBE = "2886:0066:0123ABCD"


def load(name, file):
    spec = importlib.util.spec_from_file_location(name, TOOLS / file)
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


guard = load("elf_guard", "elf-guard.py")
w2b = load("words2bin", "words2bin.py")
chk = load("check_uf2", "check_uf2.py")
logo = load("logo2rs", "logo2rs.py")
spec = load("target_spec", "target_spec.py")


def run(script, *args, env=None, cwd=None):
    full = {k: v for k, v in os.environ.items() if k != "NRF54_PROBE"}
    full.update(env or {})
    return subprocess.run(
        ["bash", "--noprofile", "--norc", str(TOOLS / script), *args],
        capture_output=True,
        text=True,
        env=full,
        cwd=cwd,
        check=False,
    )


# ---------------------------------------------------------------- synthetic ELF

SHF_ALLOC = 2
SHT_PROGBITS, SHT_NOBITS = 1, 8


def make_elf(segments=(), sections=()):
    """ELF32 LE. segments: (paddr, filesz); sections: (name, addr, size, flags, type)."""
    names = b"\0"
    offs = {}
    for name, *_ in sections:
        offs[name] = len(names)
        names += name.encode() + b"\0"
    shstr_off = len(names)
    names += b".shstrtab\0"
    ehsize, phsize, shsize = 52, 32, 40
    phoff = ehsize
    data_off = phoff + phsize * len(segments)
    shoff = data_off + len(names)
    shnum = len(sections) + 2
    hdr = b"\x7fELF" + bytes([1, 1, 1, 0]) + bytes(8)
    hdr += struct.pack(
        "<HHIIIIIHHHHHH",
        2, 40, 1, 0, phoff, shoff, 0, ehsize, phsize, len(segments), shsize, shnum, shnum - 1,
    )
    ph = b"".join(
        struct.pack("<IIIIIIII", 1, 0, paddr, paddr, filesz, filesz, 5, 4)
        for paddr, filesz in segments
    )
    sh = bytes(shsize)
    for name, addr, size, flags, typ in sections:
        sh += struct.pack("<IIIIIIIIII", offs[name], typ, flags, addr, 0, size, 0, 0, 1, 0)
    sh += struct.pack("<IIIIIIIIII", shstr_off, 3, 0, 0, data_off, len(names), 0, 0, 1, 0)
    return hdr + ph + names + sh


def hex_record(addr, kind, payload):
    body = bytes([len(payload), addr >> 8, addr & 0xFF, kind]) + bytes(payload)
    return ":" + (body + bytes([(-sum(body)) & 0xFF])).hex().upper()


class ElfGuard(unittest.TestCase):
    def test_image_inside_the_window_passes(self):
        elf = make_elf(
            segments=[(0x0, 0x1000), (0x1000, 0x2000)],
            sections=[
                (".vector_table", 0x0, 0x100, SHF_ALLOC, SHT_PROGBITS),
                (".text", 0x100, 0x20000, SHF_ALLOC, SHT_PROGBITS),
                (".data", 0x2000_0000, 0x40, SHF_ALLOC, SHT_PROGBITS),
                (".bss", 0x2000_0040, 0x400, SHF_ALLOC, SHT_NOBITS),
                (".debug_info", 0, 0x200000, 0, SHT_PROGBITS),
            ],
        )
        self.assertEqual(guard.check_elf(elf), [])

    def test_image_ending_exactly_at_app_end_passes(self):
        elf = make_elf(
            segments=[(0x14_9000, 0x1000)],
            sections=[(".text", 0x14_9000, 0x1000, SHF_ALLOC, SHT_PROGBITS)],
        )
        self.assertEqual(guard.check_elf(elf), [])

    def test_section_one_byte_past_app_end_is_refused(self):
        elf = make_elf(
            sections=[(".text", 0x14_9000, 0x1001, SHF_ALLOC, SHT_PROGBITS)],
        )
        self.assertTrue(guard.check_elf(elf))

    def test_load_segment_in_the_bond_window_is_refused(self):
        elf = make_elf(segments=[(0x14A000, 16)])
        self.assertTrue(any("outside the app window" in b for b in guard.check_elf(elf)))

    def test_load_segment_in_lfs_is_refused(self):
        self.assertTrue(guard.check_elf(make_elf(segments=[(0x14E000, 16)])))

    def test_segment_straddling_app_end_is_refused(self):
        self.assertTrue(guard.check_elf(make_elf(segments=[(0x149FF0, 0x20)])))

    def test_uicr_section_and_segment_are_refused(self):
        elf = make_elf(
            segments=[(0x00FF_D000, 4)],
            sections=[(".uicr", 0x00FF_D000, 4, SHF_ALLOC, SHT_PROGBITS)],
        )
        bad = guard.check_elf(elf)
        self.assertTrue(any("UICR" in b for b in bad), bad)

    def test_nonalloc_section_in_uicr_is_refused(self):
        elf = make_elf(sections=[(".note", 0x00FF_D800, 4, 0, SHT_PROGBITS)])
        self.assertTrue(any("UICR" in b for b in guard.check_elf(elf)))

    def test_nonalloc_section_at_or_above_bond_start_is_refused(self):
        elf = make_elf(sections=[(".odd", 0x14A000, 4, 0, SHT_PROGBITS)])
        self.assertTrue(guard.check_elf(elf))

    def test_ram_load_segment_is_refused(self):
        self.assertTrue(guard.check_elf(make_elf(segments=[(0x2000_0000, 8)])))

    def test_not_an_elf_and_truncated_elf_are_input_errors(self):
        with self.assertRaises(guard.GuardError):
            guard.check_elf(b"hello world")
        with self.assertRaises(guard.GuardError):
            guard.check_elf(make_elf()[:30])
        with self.assertRaises(guard.GuardError):
            guard.check_elf(b"\x7fELF\x02\x01" + bytes(60))

    def test_hex_inside_window_passes(self):
        text = "\n".join(
            [
                hex_record(0, 4, b"\x00\x00"),
                hex_record(0x100, 0, bytes(16)),
                hex_record(0, 4, b"\x00\x14"),
                hex_record(0x9FF0, 0, bytes(16)),  # ends at 0x14A000 exactly
                hex_record(0, 1, b""),
            ]
        )
        self.assertEqual(guard.check_hex(text), [])

    def test_hex_in_uicr_or_above_the_window_is_refused(self):
        uicr = "\n".join([hex_record(0, 4, b"\x00\xff"), hex_record(0xD000, 0, bytes(4))])
        self.assertTrue(any("UICR" in b for b in guard.check_hex(uicr)))
        above = "\n".join([hex_record(0, 4, b"\x00\x16"), hex_record(0x5000, 0, bytes(1))])
        self.assertTrue(guard.check_hex(above))
        bond = "\n".join([hex_record(0, 4, b"\x00\x14"), hex_record(0xA000, 0, bytes(1))])
        self.assertTrue(guard.check_hex(bond), "bond store start")
        straddle = "\n".join([hex_record(0, 4, b"\x00\x14"), hex_record(0x9FFF, 0, bytes(2))])
        self.assertTrue(guard.check_hex(straddle), "one byte into the bond store")
        lfs = "\n".join([hex_record(0, 4, b"\x00\x14"), hex_record(0xE000, 0, bytes(1))])
        self.assertTrue(guard.check_hex(lfs), "/lfs")

    def test_hex_address_records_with_a_bad_length_are_input_errors(self):
        for kind, payload in [(4, b"\x00"), (4, b"\x00\x00\x00"), (2, b""), (2, b"\x00\x00\x00")]:
            with self.assertRaises(guard.GuardError, msg=f"type {kind}"):
                guard.check_hex(hex_record(0, kind, payload))

    def test_elf_with_the_wrong_machine_or_extended_counts_is_refused(self):
        elf = bytearray(make_elf(segments=[(0, 16)]))
        struct.pack_into("<H", elf, 0x12, 3)  # EM_386
        with self.assertRaises(guard.GuardError):
            guard.check_elf(bytes(elf))
        elf = bytearray(make_elf(segments=[(0, 16)]))
        struct.pack_into("<H", elf, 0x2C, 0xFFFF)  # PN_XNUM
        with self.assertRaises(guard.GuardError):
            guard.check_elf(bytes(elf))
        elf = bytearray(make_elf(segments=[(0, 16)]))
        struct.pack_into("<H", elf, 0x30, 0)  # e_shnum 0 with a section table
        with self.assertRaises(guard.GuardError):
            guard.check_elf(bytes(elf))
        elf = bytearray(make_elf(segments=[(0, 16)]))
        struct.pack_into("<H", elf, 0x32, 0xFFFF)  # SHN_XINDEX
        with self.assertRaises(guard.GuardError):
            guard.check_elf(bytes(elf))

    def test_hex_with_a_bad_checksum_is_an_input_error(self):
        rec = hex_record(0, 0, bytes(4))
        with self.assertRaises(guard.GuardError):
            guard.check_hex(rec[:-2] + ("00" if rec[-2:] != "00" else "01"))

    def test_cli_exit_codes(self):
        with tempfile.TemporaryDirectory() as d:
            good, bad, junk = (Path(d) / n for n in ("good", "bad", "junk"))
            good.write_bytes(make_elf(segments=[(0, 16)]))
            bad.write_bytes(make_elf(segments=[(0x14E000, 16)]))
            junk.write_bytes(b"nope")

            def code(*a):
                return subprocess.run(
                    [sys.executable, "-I", str(TOOLS / "elf-guard.py"), *a],
                    capture_output=True,
                    check=False,
                ).returncode

            self.assertEqual(code(str(good)), 0)
            self.assertEqual(code(str(bad)), 1)
            self.assertEqual(code(str(junk)), 2)
            self.assertEqual(code(str(Path(d) / "missing")), 2)
            self.assertEqual(code(), 2)


class Words2Bin(unittest.TestCase):
    def test_words_are_little_endian(self):
        self.assertEqual(
            w2b.words_to_bytes("12345678 0xDEADBEEF\n", 2),
            bytes.fromhex("78563412efbeadde"),
        )

    def test_empty_input_with_zero_words(self):
        self.assertEqual(w2b.words_to_bytes("", 0), b"")

    def test_wrong_count_and_bad_tokens_are_rejected(self):
        for text, n in [("", 1), ("00000000", 2), ("00000000 00000000", 1)]:
            with self.assertRaises(w2b.ToolError):
                w2b.words_to_bytes(text, n)
        for tok in ["1234567", "123456789", "0xZZZZZZZZ", "-0000001", "12 345678"]:
            with self.assertRaises(w2b.ToolError, msg=tok):
                w2b.words_to_bytes(tok, 1)

    def test_cli_writes_mode_600_and_prints_the_crc(self):
        with tempfile.TemporaryDirectory() as d:
            out = Path(d) / "img.bin"
            r = subprocess.run(
                [sys.executable, "-I", str(TOOLS / "words2bin.py"), "--words", "2", "--out", str(out)],
                input="00000001 FFFFFFFE\n",
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(r.returncode, 0, r.stderr)
            data = bytes.fromhex("01000000feffffff")
            self.assertEqual(out.read_bytes(), data)
            self.assertEqual(r.stdout.strip(), f"{zlib.crc32(data):08x}")
            self.assertEqual(stat.S_IMODE(out.stat().st_mode), 0o600)
            # a second run refuses to touch the existing file
            r = subprocess.run(
                [sys.executable, "-I", str(TOOLS / "words2bin.py"), "--words", "2", "--out", str(out)],
                input="0 0",
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(r.returncode, 1)
            self.assertEqual(out.read_bytes(), data)

    def test_write_private_refuses_symlinks(self):
        with tempfile.TemporaryDirectory() as d:
            target = Path(d) / "target"
            target.write_text("keep")
            link = Path(d) / "link"
            link.symlink_to(target)
            with self.assertRaises(OSError):
                w2b.write_private(str(link), b"x")
            self.assertEqual(target.read_text(), "keep")

    def test_cli_failure_and_usage_codes(self):
        def code(*a, inp=""):
            return subprocess.run(
                [sys.executable, "-I", str(TOOLS / "words2bin.py"), *a],
                input=inp,
                capture_output=True,
                text=True,
                check=False,
            ).returncode

        self.assertEqual(code("--words", "1", inp="1 2"), 1)
        self.assertEqual(code(), 2)
        self.assertEqual(code("--words"), 2)
        self.assertEqual(code("--words", "-1"), 2)
        self.assertEqual(code("--words", "1", "/nonexistent/input"), 1)

    def manifest_dir(self, d, files=None):
        d = Path(d)
        files = files if files is not None else {"lfs.bin": bytes([7]) * 0x17000}
        for name, data in files.items():
            (d / name).write_bytes(data)
        w2b.make_manifest(str(d), list(files))
        return d

    def test_manifest_verifies_and_detects_damage(self):
        with tempfile.TemporaryDirectory() as t:
            d = self.manifest_dir(t, {"lfs.bin": b"a" * 0x17000, "bond.bin": b"b" * 0x4000})
            w2b.verify_manifest(str(d))
            self.assertEqual(stat.S_IMODE((d / ".crc").stat().st_mode), 0o600)
            (d / "bond.bin").write_bytes(b"c" * 0x4000)  # same size, other bytes
            with self.assertRaises(w2b.ToolError):
                w2b.verify_manifest(str(d))
            (d / "bond.bin").write_bytes(b"b" * 0x3FFF)  # wrong size
            with self.assertRaises(w2b.ToolError):
                w2b.verify_manifest(str(d))
            (d / "bond.bin").unlink()  # listed but gone
            with self.assertRaises(w2b.ToolError):
                w2b.verify_manifest(str(d))

    def board_dir(self, t, board_text, listed=True):
        names = ["lfs.bin"] + (["board.txt"] if listed else [])
        d = Path(t)
        (d / "lfs.bin").write_bytes(b"a" * 0x17000)
        if board_text is not None:
            (d / "board.txt").write_text(board_text)
        w2b.make_manifest(t, names)
        return d

    def test_board_txt_matching_is_accepted(self):
        good = "format=1\nboard=xiao-nrf54l15\nchip=nRF54L15\nsource=xtask backup\n"
        with tempfile.TemporaryDirectory() as t:
            self.board_dir(t, good)
            w2b.verify_manifest(t)

    def test_board_txt_for_another_board_is_refused(self):
        for text in (
            "format=1\nboard=heltec-t1\nchip=nRF54L15\nsource=x\n",
            "format=1\nboard=ablabs-xiao-nrf54l15-lr2021\nchip=nRF54L15\nsource=x\n",
            "format=1\nboard=xiao-nrf54l15\nchip=nRF52840\nsource=x\n",
            "format=2\nboard=xiao-nrf54l15\nchip=nRF54L15\nsource=x\n",
            "format=1\nboard=xiao-nrf54l15\nchip=nRF54L15\n",
            "format=1\nboard=xiao-nrf54l15\nboard=xiao-nrf54l15\nchip=nRF54L15\nsource=x\n",
            "garbage\n",
        ):
            with tempfile.TemporaryDirectory() as t:
                self.board_dir(t, text)
                with self.assertRaises(w2b.ToolError, msg=text):
                    w2b.verify_manifest(t)

    def test_backup_without_board_txt_is_legacy_and_accepted(self):
        with tempfile.TemporaryDirectory() as t:
            self.board_dir(t, None, listed=False)
            w2b.verify_manifest(t)

    def test_board_txt_the_manifest_does_not_list_is_refused(self):
        good = "format=1\nboard=xiao-nrf54l15\nchip=nRF54L15\nsource=x\n"
        with tempfile.TemporaryDirectory() as t:
            self.board_dir(t, good, listed=False)
            with self.assertRaises(w2b.ToolError):
                w2b.verify_manifest(t)

    def test_manifest_sizes_are_pinned_to_the_windows(self):
        with tempfile.TemporaryDirectory() as t:
            d = Path(t)
            (d / "lfs.bin").write_bytes(b"a" * 0x17000)
            (d / "full.bin").write_bytes(b"f" * (0x165000 + 4))
            with self.assertRaises(w2b.ToolError):
                w2b.make_manifest(t, ["lfs.bin", "full.bin"])
            # a hand-written manifest cannot launder the size either
            import hashlib
            h = hashlib.sha256((d / "lfs.bin").read_bytes()).hexdigest()
            hf = hashlib.sha256((d / "full.bin").read_bytes()).hexdigest()
            (d / ".crc").write_text(f"{h} {0x17000} lfs.bin\n{hf} {0x165004} full.bin\n")
            with self.assertRaises(w2b.ToolError):
                w2b.verify_manifest(t)
            (d / "full.bin").write_bytes(b"f" * 0x165000)
            w2b.make_manifest(t, ["lfs.bin", "full.bin"])
            w2b.verify_manifest(t)

    def test_manifest_refuses_symlinked_files(self):
        with tempfile.TemporaryDirectory() as t:
            d = self.manifest_dir(t)
            real = Path(t) / "real.bin"
            (d / "lfs.bin").rename(real)
            (d / "lfs.bin").symlink_to(real)
            with self.assertRaises(w2b.ToolError):
                w2b.verify_manifest(t)
        with tempfile.TemporaryDirectory() as t:
            d = self.manifest_dir(t)
            real = Path(t) / "real.crc"
            (d / ".crc").rename(real)
            (d / ".crc").symlink_to(real)
            with self.assertRaises(w2b.ToolError):
                w2b.verify_manifest(t)

    def test_manifest_without_lfs_or_crc_or_with_bad_lines_fails(self):
        with tempfile.TemporaryDirectory() as t:
            d = Path(t)
            with self.assertRaises(w2b.ToolError):  # no .crc at all
                w2b.verify_manifest(t)
            with self.assertRaises(w2b.ToolError):
                w2b.make_manifest(t, ["bond.bin"])
            sha = "0" * 64
            for line in [
                f"{sha} 16384 bond.bin",  # no lfs.bin entry
                f"{sha[:-1]}z 94208 lfs.bin",
                f"{sha} 94208",
                f"{sha} 94208 ../lfs.bin",
                f"{sha} 94208 /etc/passwd",
                f"{sha} 94208 .crc",
                f"{sha} 94208 other.bin",
                f"{sha} 94208 lfs.bin\n{sha} 94208 lfs.bin",
                "00000000 94208 lfs.bin",  # the old CRC32 form
            ]:
                (d / ".crc").write_text(line + "\n")
                with self.assertRaises(w2b.ToolError, msg=line):
                    w2b.verify_manifest(t)


# ---------------------------------------------------------------- shell tools

STUB = r'''#!/usr/bin/env python3
import os, sys
log = os.environ["STUB_LOG"]
with open(log, "a") as f:
    f.write(" ".join(sys.argv[1:]) + "\n")
sub = sys.argv[1]
if sub == "list":
    print(os.environ.get("STUB_LIST", "The following debug probes were found:\n"
          "[0]: Seeed Studio XIAO nrf54 CMSIS-DAP -- 2886:0066-1:0123ABCD (CMSIS-DAP)\n"
          "[1]: ESP JTAG -- 303a:1001:AA:BB:CC:DD:EE:FF (EspJtag)"))
elif sub == "read":
    if "--help" in sys.argv:
        sys.exit(0)
    a = sys.argv
    i = a.index("b32")
    addr, n = int(a[i + 1], 0), int(a[i + 2])
    if os.environ.get("STUB_ATTACH_FAIL") and (addr, n) == (0, 1):
        sys.exit(3)
    salt = 0
    if os.environ.get("STUB_FLIP"):
        cnt = os.environ["STUB_FLIP"]
        k = int(open(cnt).read()) if os.path.exists(cnt) else 0
        open(cnt, "w").write(str(k + 1))
        salt = k // 2 if os.environ.get("STUB_FLIP_ON") and k % 2 else 0
    if os.environ.get("STUB_READ_CORRUPT"):
        salt = 99
    words = ((((addr >> 2) + j) * 2654435761 + salt) & 0xFFFFFFFF for j in range(n))
    print(" ".join(f"{w:08x}" for w in words))
elif os.environ.get("STUB_FAIL") == sub:
    sys.exit(3)
'''


class CheckUf2(unittest.TestCase):
    def image(self, blocks, family=0xADA52840):
        out = b""
        for i, (addr, size) in enumerate(blocks):
            hdr = struct.pack("<8I", 0x0A324655, 0x9E5D5157, 0x2000, addr, size, i, len(blocks), family)
            out += hdr + bytes(476) + struct.pack("<I", 0x0AB16F30)
        return out

    def check(self, data, base=0x27000):
        with tempfile.TemporaryDirectory() as d:
            f = Path(d) / "x.uf2"
            f.write_bytes(data)
            try:
                chk.main(str(f), base)
            except SystemExit as e:
                return e.code
        return None

    def test_good(self):
        self.assertIsNone(self.check(self.image([(0x27000, 256), (0x27100, 256)])))

    def test_wrong_base(self):
        self.assertIn("lowest address", self.check(self.image([(0x28000, 256)])))

    def test_reaches_limit(self):
        self.assertIn("must stay below", self.check(self.image([(0xCFF80, 256)]), 0xCFF80))

    def test_wrong_family(self):
        self.assertIn("family", self.check(self.image([(0x27000, 256)], family=1)))

    def test_bad_size(self):
        self.assertIn("multiple of 512", self.check(b"x" * 100))


class Logo2Rs(unittest.TestCase):
    def test_checked_in_logo_art_is_current(self):
        self.assertEqual(
            logo.OUT.read_text(), logo.generate(),
            "fw-nrf/src/pure/logo_art.rs is stale: run python3 -I fw-nrf/tools/logo2rs.py",
        )

    def test_colour_round_trips_and_keeps_black_exact(self):
        colour, _ = logo.build()
        self.assertLessEqual(len(colour["palette"]), 16)
        self.assertEqual(colour["palette"][0], 0)
        self.assertEqual(logo.decode_rle4(colour["data"]), colour["index"])
        self.assertEqual(len(colour["index"]), colour["w"] * colour["h"])
        # The corners are transparent in the source: exact black, so no box shows on the screen.
        self.assertEqual(colour["index"][0], 0)
        self.assertEqual(colour["index"][-1], 0)

    def test_mono_round_trips(self):
        _, mono = logo.build()
        self.assertEqual(logo.decode_mono(mono["data"]), mono["bits"])
        self.assertIn(1, mono["bits"])
        self.assertIn(0, mono["bits"])

    def test_rle4_splits_runs_longer_than_16(self):
        idx = [3] * 16 + [5] * 17 + [0]
        data = logo.encode_rle4(idx)
        self.assertEqual(data, bytes([0x3F, 0x5F, 0x50, 0x00]))
        self.assertEqual(logo.decode_rle4(data), idx)
        self.assertEqual(logo.encode_rle4([]), b"")

    def test_mono_runs_past_255_and_ink_first(self):
        for bits in ([1, 1, 0], [0] * 255 + [1], [0] * 600, [1] * 256, []):
            data = logo.encode_mono(bits)
            self.assertEqual(logo.decode_mono(data), bits, bits[:4])
        self.assertEqual(logo.encode_mono([1, 1, 0]), bytes([0, 2, 1]))
        self.assertEqual(logo.encode_mono([0] * 255 + [1]), bytes([255, 1]))
        self.assertEqual(logo.encode_mono([0] * 256), bytes([255, 0, 1]))

    def test_png_reader_refuses_other_formats(self):
        with tempfile.TemporaryDirectory() as d:
            f = Path(d) / "x.png"
            f.write_bytes(b"GIF89a")
            with self.assertRaises(ValueError):
                logo.read_png(f)
            ihdr = struct.pack(">IIBBBBB", 1, 1, 8, 2, 0, 0, 0)
            chunk = struct.pack(">I", len(ihdr)) + b"IHDR" + ihdr + struct.pack(">I", zlib.crc32(b"IHDR" + ihdr))
            f.write_bytes(b"\x89PNG\r\n\x1a\n" + chunk)
            with self.assertRaises(ValueError):
                logo.read_png(f)


class Shell(unittest.TestCase):
    def setUp(self):
        self._t = tempfile.TemporaryDirectory()
        self.addCleanup(self._t.cleanup)
        self.tmp = Path(self._t.name)
        stub = self.tmp / "probe-rs"
        stub.write_text(STUB)
        stub.chmod(0o755)
        self.log = self.tmp / "log"
        self.log.write_text("")
        self.env = {
            "PROBE_RS": str(stub),
            "STUB_LOG": str(self.log),
            "NRF54_TEST": "1",
            "NRF54_PROBE": PROBE,
        }

    def calls(self):
        return [ln for ln in self.log.read_text().splitlines() if ln]

    def assert_all_pinned(self):
        for c in self.calls():
            if c.startswith(("list", "read --help")):
                continue
            self.assertIn(f"--probe {PROBE}", c)
            self.assertIn("--chip nRF54L15", c)
            self.assertIn("--non-interactive", c)
            self.assertNotIn("--chip-erase", c)

    # -- backup
    def backup(self, out, **env):
        return run("nrf54-backup.sh", str(out), env={**self.env, **env})

    def test_backup_writes_private_verified_files(self):
        out = self.tmp / "bk"
        r = self.backup(out)
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertEqual(stat.S_IMODE(out.stat().st_mode), 0o700)
        names = {"lfs.bin", "bond.bin", "full.bin", "board.txt", ".crc"}
        self.assertEqual({p.name for p in out.iterdir()}, names)
        for n in names:
            self.assertEqual(stat.S_IMODE((out / n).stat().st_mode), 0o600, n)
        self.assertEqual((out / "lfs.bin").stat().st_size, 23552 * 4)
        self.assertEqual((out / "bond.bin").stat().st_size, 16384)
        self.assertEqual((out / "full.bin").stat().st_size, 0x165000)
        w2b.verify_manifest(str(out))
        # board.txt is listed in the manifest and is what xtask writes for the xiao54.
        self.assertEqual(
            (out / "board.txt").read_text(),
            "format=1\nboard=xiao-nrf54l15\nchip=nRF54L15\nsource=nrf54-backup.sh\n",
        )
        self.assertIn("board.txt", (out / ".crc").read_text())
        reads = [c for c in self.calls() if c.startswith("read --chip")]
        self.assertEqual(len(reads), 6, "each region is read twice")
        self.assertTrue(any("b32 0x14E000 23552" in c for c in reads))
        self.assert_all_pinned()
        # the readback is little-endian memory order of the stub's words
        first = struct.unpack_from("<I", (out / "lfs.bin").read_bytes())[0]
        self.assertEqual(first, ((0x14E000 >> 2) * 2654435761) & 0xFFFFFFFF)

    def test_backup_refuses_a_missing_or_wrong_probe_before_any_read(self):
        for listing in [
            "The following debug probes were found:\n[0]: ESP JTAG -- 303a:1001:AA (EspJtag)",
            "[0]: X -- 2886:0066-1:0123ABCD (CMSIS-DAP)\n[1]: X -- 2886:0066-1:0123ABCD (CMSIS-DAP)",
            "[0]: X -- 2886:0066-1:OTHERSERIAL (CMSIS-DAP)",
        ]:
            out = self.tmp / "bk"
            r = self.backup(out, STUB_LIST=listing)
            self.assertNotEqual(r.returncode, 0, listing)
            self.assertEqual([c for c in self.calls() if not c.startswith("list")], [])
            self.assertFalse(out.exists())

    def test_backup_fails_when_two_reads_differ_and_leaves_no_manifest(self):
        out = self.tmp / "bk"
        r = self.backup(out, STUB_FLIP=str(self.tmp / "cnt"), STUB_FLIP_ON="1")
        self.assertNotEqual(r.returncode, 0)
        self.assertIn("differ", r.stderr)
        self.assertFalse((out / ".crc").exists())
        self.assertEqual([p.name for p in out.iterdir()], [])

    def test_backup_refuses_a_non_empty_directory(self):
        out = self.tmp / "bk"
        out.mkdir()
        (out / "keep").write_text("x")
        r = self.backup(out)
        self.assertNotEqual(r.returncode, 0)
        self.assertEqual([c.split()[0] for c in self.calls()], ["list"])
        self.assertEqual([p.name for p in out.iterdir()], ["keep"])

    def test_backup_refuses_an_unignored_git_work_tree(self):
        repo = self.tmp / "repo"
        repo.mkdir()
        subprocess.run(["git", "init", "-q", str(repo)], check=True)
        r = self.backup(repo / "bk")
        self.assertNotEqual(r.returncode, 0)
        self.assertIn("git", r.stderr)
        (repo / ".gitignore").write_text("bk/\n")
        r = self.backup(repo / "bk2")
        self.assertNotEqual(r.returncode, 0)  # bk2 is not ignored
        self.assertEqual(self.backup(repo / "bk").returncode, 0)

    def test_backup_fails_closed_without_git_and_cleans_up(self):
        bindir = self.tmp / "bin"
        bindir.mkdir()
        import shutil
        for t in ["bash", "env", "dirname", "mkdir", "chmod", "ls", "mktemp", "grep", "rm",
                  "mv", "python3", "cat", "cp", "awk", "sort", "head"]:
            src = shutil.which(t)
            if src:
                (bindir / t).symlink_to(src)
        env = {"PATH": str(bindir)}
        out = self.tmp / "bk"
        r = self.backup(out, **env)
        self.assertNotEqual(r.returncode, 0)
        self.assertIn("git", r.stderr)
        self.assertEqual([c for c in self.calls() if c.startswith("read")], [])
        out2 = self.tmp / "bk2"
        r = self.backup(out2, NRF54_ALLOW_NO_GIT="1", **env)
        self.assertEqual(r.returncode, 0, r.stderr)

    # -- recover
    def good_backup(self):
        out = self.tmp / "bk"
        self.assertEqual(self.backup(out).returncode, 0)
        self.log.write_text("")
        return out

    def recover(self, out, *extra, **env):
        return run("nrf54-recover.sh", "--backup", str(out), *extra, env={**self.env, **env})

    def test_recover_refuses_without_or_with_a_bad_manifest(self):
        out = self.good_backup()
        (out / "lfs.bin").write_bytes(b"\0" * (23552 * 4))  # same size, other content
        r = self.recover(out)
        self.assertNotEqual(r.returncode, 0)
        self.assertEqual(self.calls(), [], "no probe-rs call before the gate passes")
        out2 = self.good_backup_again()
        (out2 / ".crc").unlink()
        self.assertNotEqual(self.recover(out2).returncode, 0)
        self.assertEqual(self.calls(), [])
        self.assertNotEqual(self.recover(self.tmp / "nodir").returncode, 0)
        self.assertNotEqual(
            run("nrf54-recover.sh", env=self.env).returncode, 0, "no arguments"
        )
        self.assertEqual(self.calls(), [])

    def good_backup_again(self):
        out = self.tmp / "bk2"
        self.assertEqual(self.backup(out).returncode, 0)
        self.log.write_text("")
        return out

    def test_recover_erases_all_restores_lfs_verifies_and_resets(self):
        out = self.good_backup()
        r = self.recover(out)
        self.assertEqual(r.returncode, 0, r.stderr)
        calls = self.calls()
        kinds = [c.split()[0] for c in calls]
        self.assertEqual(kinds[0], "list")
        self.assertEqual(kinds[1:4], ["erase", "download", "read"])
        self.assertEqual(kinds[-1], "reset")
        self.assertIn("--allow-erase-all", calls[1])
        dl = calls[2]
        self.assertIn("--binary-format bin", dl)
        self.assertIn("--base-address 0x14E000", dl)
        self.assertTrue(dl.endswith("lfs.bin"))
        self.assertEqual(sum(k == "erase" for k in kinds), 1)
        self.assert_all_pinned()
        self.assertEqual(list(out.glob(".tmp.*")), [], "temp dir removed")

    def test_recover_fails_when_the_readback_differs(self):
        out = self.good_backup()
        r = self.recover(out, STUB_READ_CORRUPT="1")
        self.assertNotEqual(r.returncode, 0)
        self.assertNotIn("reset", [c.split()[0] for c in self.calls()])

    def add_stock(self, out, records):
        (out / "stock.hex").write_text("\n".join(records + [hex_record(0, 1, b"")]) + "\n")
        subprocess.run(
            [sys.executable, "-I", str(TOOLS / "words2bin.py"), "--make-manifest", str(out),
             "lfs.bin", "bond.bin", "full.bin", "stock.hex",
             *(["board.txt"] if (out / "board.txt").exists() else [])],
            check=True,
        )

    GOOD_HEX = [hex_record(0, 4, b"\x00\x00"), hex_record(0, 0, bytes(4))]

    def test_recover_flashes_copies_not_the_backup_directory(self):
        out = self.good_backup()
        self.assertEqual(self.recover(out).returncode, 0)
        dl = [c for c in self.calls() if c.startswith("download")]
        self.assertTrue(dl)
        for c in dl:
            self.assertNotIn(str(out), c, "download must read the verified private copy")

    def test_recover_refuses_symlinked_backup_files(self):
        out = self.good_backup()
        real = self.tmp / "elsewhere.bin"
        (out / "lfs.bin").rename(real)
        (out / "lfs.bin").symlink_to(real)
        self.assertNotEqual(self.recover(out).returncode, 0)
        self.assertEqual(self.calls(), [])

    def test_recover_restores_stock_hex_only_with_the_flag_and_the_guard(self):
        out = self.good_backup()
        self.add_stock(out, self.GOOD_HEX)
        self.assertEqual(self.recover(out).returncode, 0)
        self.assertFalse(any("stock.hex" in c for c in self.calls()), "no flag, no stock.hex")
        self.log.write_text("")
        self.assertEqual(self.recover(out, "--stock-hex").returncode, 0)
        dls = [c for c in self.calls() if c.startswith("download")]
        self.assertEqual(len(dls), 2)
        self.assertIn("--binary-format hex", dls[0])
        self.assertTrue(dls[1].endswith("lfs.bin"), "lfs.bin is written last")
        for name, recs in [
            ("uicr", [hex_record(0, 4, b"\x00\xff"), hex_record(0xD000, 0, bytes(4))]),
            ("bond", [hex_record(0, 4, b"\x00\x14"), hex_record(0xA000, 0, bytes(4))]),
            ("lfs", [hex_record(0, 4, b"\x00\x14"), hex_record(0xE000, 0, bytes(4))]),
            ("badlen", [hex_record(0, 4, b"\x00")]),
        ]:
            self.log.write_text("")
            self.add_stock(out, recs)
            self.assertNotEqual(self.recover(out, "--stock-hex").returncode, 0, name)
            self.assertEqual(self.calls(), [], f"{name}: refused before any probe command")

    def test_recover_stock_hex_must_be_in_the_manifest(self):
        out = self.good_backup()
        (out / "stock.hex").write_text("\n".join(self.GOOD_HEX + [hex_record(0, 1, b"")]) + "\n")
        self.assertNotEqual(self.recover(out, "--stock-hex").returncode, 0)
        self.assertEqual(self.calls(), [])

    def test_recover_stock_hex_and_restore_full_are_exclusive(self):
        out = self.good_backup()
        self.add_stock(out, self.GOOD_HEX)
        r = self.recover(out, "--stock-hex", "--restore-full")
        self.assertNotEqual(r.returncode, 0)
        self.assertIn("exclusive", r.stderr)
        self.assertEqual(self.calls(), [])

    def test_recover_restore_full_needs_the_flag_and_an_exact_size(self):
        out = self.good_backup()
        self.assertEqual(self.recover(out).returncode, 0)
        self.assertFalse(any("full.bin" in c for c in self.calls()))
        self.log.write_text("")
        self.assertEqual(self.recover(out, "--restore-full").returncode, 0)
        dls = [c for c in self.calls() if c.startswith("download")]
        self.assertEqual(len(dls), 2)
        self.assertIn("--base-address 0x0", dls[0])
        self.assertTrue(dls[0].endswith("full.bin"))
        self.assertTrue(dls[1].endswith("lfs.bin"), "lfs.bin is written last")
        # a full.bin that reaches past 0x165000 (towards UICR) is refused before the erase,
        # even with a manifest that vouches for it
        import hashlib
        self.log.write_text("")
        big = b"\0" * (0x165000 + 4)
        (out / "full.bin").write_bytes(big)
        lfs = (out / "lfs.bin").read_bytes()
        (out / ".crc").write_text(
            f"{hashlib.sha256(lfs).hexdigest()} {len(lfs)} lfs.bin\n"
            f"{hashlib.sha256(big).hexdigest()} {len(big)} full.bin\n"
        )
        self.assertNotEqual(self.recover(out, "--restore-full").returncode, 0)
        self.assertNotEqual(self.recover(out).returncode, 0)
        self.assertEqual(self.calls(), [])

    def test_recover_honours_probe_rs_only_in_test_mode(self):
        out = self.good_backup()
        r = self.recover(out, NRF54_TEST="")
        self.assertNotEqual(r.returncode, 0)
        self.assertIn("PROBE_RS", r.stderr)
        self.assertEqual(self.calls(), [], "the stub was never run")

    def test_probe_rs_override_is_gated_in_the_common_library(self):
        common = (TOOLS / "nrf54-common.sh").read_text()
        self.assertIn('[ "${NRF54_TEST:-}" = 1 ]', common)
        self.assertIn("PROBE_RS=probe-rs", common)

    # -- flash
    def flash(self, elf, **env):
        return run("nrf54-flash.sh", str(elf), env={**self.env, "NRF54_ATTACH_WAIT_S": "0", **env})

    def test_flash_guards_downloads_verified_resets_and_attaches(self):
        elf = self.tmp / "app.elf"
        elf.write_bytes(make_elf(segments=[(0, 64)], sections=[(".text", 0, 64, SHF_ALLOC, SHT_PROGBITS)]))
        r = self.flash(elf)
        self.assertEqual(r.returncode, 0, r.stderr)
        kinds = [c.split()[0] for c in self.calls()]
        self.assertEqual(kinds, ["list", "download"] + ["write"] * 4 + ["reset", "read"])
        self.assertIn("--verify", self.calls()[1])
        self.assertTrue(self.calls()[1].endswith("image.elf"), "a private copy is flashed")
        self.assertNotIn("app.elf", self.calls()[1])
        # The leftover: GPREGRET[1] and the marker word of the retained block, for each main
        # stack size (not the clock words, not UICR), cleared after the download and before the
        # reset.
        self.assertTrue(self.calls()[2].endswith("b32 0x5010E504 0"), self.calls()[2])
        self.assertTrue(self.calls()[3].endswith("b32 0x20039FEC 0"), self.calls()[3])
        self.assertTrue(self.calls()[4].endswith("b32 0x20039BEC 0"), self.calls()[4])
        self.assertTrue(self.calls()[5].endswith("b32 0x200393EC 0"), self.calls()[5])
        self.assertIn("b32 0x0 1", self.calls()[7])
        self.assert_all_pinned()

    def test_flash_refuses_an_out_of_window_elf_without_touching_the_probe(self):
        for segs in ([(0x14E000, 16)], [(0x00FFD000, 4)]):
            elf = self.tmp / "bad.elf"
            elf.write_bytes(make_elf(segments=segs))
            self.assertNotEqual(self.flash(elf).returncode, 0)
            self.assertEqual(self.calls(), [])
        junk = self.tmp / "junk.elf"
        junk.write_text("not an elf")
        self.assertNotEqual(self.flash(junk).returncode, 0)
        self.assertNotEqual(self.flash(self.tmp / "missing.elf").returncode, 0)
        self.assertEqual(self.calls(), [])

    def test_flash_refuses_a_wrong_probe_and_a_failed_download(self):
        elf = self.tmp / "app.elf"
        elf.write_bytes(make_elf(segments=[(0, 64)]))
        r = self.flash(elf, STUB_LIST="[0]: ESP JTAG -- 303a:1001:AA (EspJtag)")
        self.assertNotEqual(r.returncode, 0)
        self.assertEqual([c.split()[0] for c in self.calls()], ["list"])
        self.log.write_text("")
        r = self.flash(elf, STUB_FAIL="download")
        self.assertNotEqual(r.returncode, 0)
        self.assertNotIn("reset", [c.split()[0] for c in self.calls()])
        self.assertNotIn("write", [c.split()[0] for c in self.calls()])

    def test_flash_only_writes_ram_and_power_registers(self):
        elf = self.tmp / "app.elf"
        elf.write_bytes(make_elf(segments=[(0, 64)]))
        self.assertEqual(self.flash(elf).returncode, 0)
        writes = [c for c in self.calls() if c.split()[0] == "write"]
        self.assertEqual(len(writes), 4)
        for c in writes:
            addr = int(c.split()[-2], 16)
            self.assertTrue(0x20000000 <= addr < 0x20040000 or 0x5010E000 <= addr < 0x5010F000, c)

    def test_flash_reports_an_attach_failure(self):
        elf = self.tmp / "app.elf"
        elf.write_bytes(make_elf(segments=[(0, 64)]))
        r = self.flash(elf, STUB_ATTACH_FAIL="1")
        self.assertNotEqual(r.returncode, 0)
        self.assertIn("cannot be attached", r.stderr)

    def test_flash_refuses_option_like_file_names(self):
        elf = self.tmp / "-x.elf"
        elf.write_bytes(make_elf(segments=[(0, 64)]))
        r = run("nrf54-flash.sh", "-x.elf", env=self.env, cwd=self.tmp)
        self.assertNotEqual(r.returncode, 0)
        self.assertEqual(self.calls(), [])

    def test_flash_rejects_a_bad_wait_and_bad_usage(self):
        elf = self.tmp / "app.elf"
        elf.write_bytes(make_elf(segments=[(0, 64)]))
        self.assertNotEqual(self.flash(elf, NRF54_ATTACH_WAIT_S="1; reboot").returncode, 0)
        self.assertNotEqual(run("nrf54-flash.sh", env=self.env).returncode, 0)
        self.assertNotEqual(run("nrf54-flash.sh", "a", "b", env=self.env).returncode, 0)
        self.assertEqual(self.calls(), [])

    # -- NRF54_PROBE override
    ALT = "0D28:0204:ABC123def"

    def test_probe_override_is_pinned_everywhere_and_derives_the_list_regex(self):
        # the default probe is also attached: only the override may be used
        listing = (
            "[0]: X -- 0D28:0204-0:ABC123def (CMSIS-DAP)\n"
            "[1]: Y -- 2886:0066-1:0123ABCD (CMSIS-DAP)"
        )
        r = self.backup(self.tmp / "bk", NRF54_PROBE=self.ALT, STUB_LIST=listing)
        self.assertEqual(r.returncode, 0, r.stderr)
        probes = [c for c in self.calls() if not c.startswith(("list", "read --help"))]
        self.assertTrue(probes)
        for c in probes:
            self.assertIn(f"--probe {self.ALT} ", c + " ")
            self.assertNotIn(PROBE, c)

    def test_probe_override_needs_exactly_one_matching_probe(self):
        for listing in [
            "[0]: X -- 2886:0066-1:0123ABCD (CMSIS-DAP)",
            "[0]: X -- 0D28:0204-0:ABC123def (CMSIS-DAP)\n[1]: X -- 0D28:0204-1:ABC123def (CMSIS-DAP)",
            "[0]: X -- 0D28:0204-0:ABC123defX (CMSIS-DAP)",
        ]:
            self.log.write_text("")
            r = self.backup(self.tmp / "bk", NRF54_PROBE=self.ALT, STUB_LIST=listing)
            self.assertNotEqual(r.returncode, 0, listing)
            self.assertEqual([c for c in self.calls() if not c.startswith("list")], [], listing)

    def test_probe_override_rejects_malformed_values_before_any_probe_call(self):
        elf = self.tmp / "app.elf"
        elf.write_bytes(make_elf(segments=[(0, 64)]))
        bad = [
            "", " ", "2886:0066", "2886:0066:", "286:0066:AB", "2886:00667:AB", "GGGG:0066:AB",
            "2886:0066:AB CD", " 2886:0066:AB", "2886:0066:AB ", "2886:0066:AB\n",
            "2886:0066:AB\nX", "--probe", "-x", "2886:0066:AB:CD", "2886:0066:AB;ls",
            "2886:0066:$(id)", "2886:0066:A.B", "2886:0066:A-B", "2886:0066-1:AB",
            "2886:0066:ÄB",
        ]
        for v in bad:
            for script, args in [
                ("nrf54-backup.sh", [str(self.tmp / "bk")]),
                ("nrf54-flash.sh", [str(elf)]),
                ("nrf54-recover.sh", ["--backup", str(self.tmp)]),
            ]:
                r = run(script, *args, env={**self.env, "NRF54_PROBE": v})
                self.assertNotEqual(r.returncode, 0, (script, v))
                self.assertIn("NRF54_PROBE must be", r.stderr, (script, v))
                self.assertEqual(self.calls(), [], (script, v))

    def test_probe_override_does_not_relax_the_probe_rs_refusal(self):
        r = run(
            "nrf54-recover.sh", "--backup", str(self.tmp),
            env={"PROBE_RS": "/bin/true", "NRF54_PROBE": self.ALT, "NRF54_TEST": ""},
        )
        self.assertNotEqual(r.returncode, 0)
        self.assertIn("non-default PROBE_RS", r.stderr)

    # -- static contracts
    def test_scripts_never_name_the_chip_erase_option_or_uicr(self):
        for f in TOOLS.glob("nrf54-*.sh"):
            text = f.read_text()
            code = "\n".join(ln for ln in text.splitlines() if not ln.lstrip().startswith("#"))
            self.assertNotIn("chip-erase", text, f.name)
            self.assertNotIn("FFD000", code.upper(), f.name)
            if f.name != "nrf54-common.sh":
                self.assertIn("set -euo pipefail", text)
        common = (TOOLS / "nrf54-common.sh").read_text()
        self.assertIn("--probe", common)

    def test_built_in_probe_default_is_a_valid_selector(self):
        # Source the library with NRF54_PROBE unset and read the default back, so the
        # test checks its shape without spelling out the serial.
        env = {k: v for k, v in os.environ.items() if k != "NRF54_PROBE"}
        r = subprocess.run(
            ["bash", "--noprofile", "--norc", "-c", 'source "$1"; printf %s "$NRF54_PROBE"', "_",
             str(TOOLS / "nrf54-common.sh")],
            capture_output=True, text=True, env=env, check=False,
        )
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertRegex(r.stdout, r"^[0-9A-Fa-f]{4}:[0-9A-Fa-f]{4}:[0-9A-Za-z]+$")

    def test_every_python_tool_runs_isolated(self):
        for f in TOOLS.glob("nrf54-*.sh"):
            for line in f.read_text().splitlines():
                self.assertNotRegex(line, r"(?<![\w-])python3 (?!-I)", f"{f.name}: {line}")


class TargetSpec(unittest.TestCase):
    """The nRF52840 target without a frame pointer. CI compares it with the compiler's own."""

    def test_only_the_frame_pointer_and_the_description_change(self):
        text = spec.without_frame_pointer(
            {"arch": "arm", "frame-pointer": "always", "metadata": {"tier": 2}})
        self.assertEqual(json.loads(text), {"arch": "arm", "frame-pointer": "may-omit"})

    def test_a_target_that_forces_no_frame_pointer_is_reported(self):
        for builtin in ({}, {"frame-pointer": "may-omit"}):
            with self.assertRaises(SystemExit):
                spec.without_frame_pointer(builtin)

    def test_the_build_uses_the_file(self):
        try:
            import tomllib  # Python 3.11
        except ImportError:
            self.skipTest("needs Python 3.11 for tomllib")
        fw = TOOLS.parent
        config = tomllib.loads((fw / ".cargo" / "config.toml").read_text(encoding="utf-8"))
        self.assertEqual(fw / config["build"]["target"], spec.FILE)
        self.assertEqual(json.loads(spec.FILE.read_text(encoding="utf-8"))["frame-pointer"], "may-omit")
        # Its flags are under the name of the target, which is that of the file.
        self.assertIn(spec.FILE.stem, config["target"])


if __name__ == "__main__":
    unittest.main()
