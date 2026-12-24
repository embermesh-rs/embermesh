#!/usr/bin/env python3
"""Tests of the host side of `ui shot` (tdeck_shot.py, and the console reader of tdeck_ota.py),
without a board: the pictures come from a small reference coder written here, and a stand-in
device sends them with lines lost, damaged, cut and refused.

    python3 -I fw-esp/tools/hil/tdeck-ota/test_shot.py

The Rust side runs the decoder on whole pictures of the simulator's screens
(`the_python_decoder_reads_what_the_coder_writes` in em-ui), which is what proves the two coders
agree. Standard library only; pyserial is
not needed (a stand-in module is used when it is missing).
"""

import os
import re
import shutil
import stat
import subprocess
import sys
import tempfile
import types
import unittest
import zlib

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)

try:
    import serial  # noqa: F401
except ImportError:  # the console reader is tested without a port
    stub = types.ModuleType("serial")
    stub.Serial = object
    stub.SerialException = OSError
    sys.modules["serial"] = stub

import tdeck_ota  # noqa: E402
import tdeck_shot  # noqa: E402

W, H = 320, 240
CHUNK = 72


def reference_picture():
    """A picture of 320 x 240 pixels: a plain background with a patch of noise at the top, so
    that it has both packet kinds and about a hundred data lines."""
    px = [0xFFFF] * (W * H)
    x = 12345
    for i in range(4000):
        x = (x * 1103515245 + 12345) & 0x7FFFFFFF
        px[i] = (x >> 8) & 0xFFFF
    for i in range(W * 100, W * 110):
        px[i] = 0x001F
    return px


def encode_rle(px):
    """The coding of `em-ui/src/shot.rs`, written again: runs of 3 or more pixels as a repeat
    packet, the rest in literal packets of up to 128."""
    out = bytearray()
    lit = []

    def flush():
        while lit:
            part = lit[:128]
            del lit[:128]
            out.append(len(part) - 1)
            for p in part:
                out.extend(p.to_bytes(2, "big"))

    i = 0
    while i < len(px):
        j = i
        while j + 1 < len(px) and px[j + 1] == px[i] and j - i + 1 < 129:
            j += 1
        if j - i + 1 >= 3:
            flush()
            out.append(0x80 + (j - i + 1) - 2)
            out.extend(px[i].to_bytes(2, "big"))
        else:
            lit.extend(px[i : j + 1])
        i = j + 1
    flush()
    return bytes(out)


def make_lines(px, page="apps"):
    """The lines the device writes for `px`, header first, as strings."""
    import base64

    coded = encode_rle(px)
    raw = b"".join(p.to_bytes(2, "big") for p in px)
    chunks = [coded[i : i + CHUNK] for i in range(0, len(coded), CHUNK)]
    n = len(chunks)
    out = [seal(0, "H", "w=320 h=240 fmt=rle565 page=%s bytes=%d lines=%d chunk=72" % (page, len(coded), n))]
    for k, c in enumerate(chunks, 1):
        out.append(seal(k, "D", base64.b64encode(c).decode()))
    out.append(seal(n + 1, "E", "lines=%d bytes=%d px_crc=%08X" % (n, len(coded), zlib.crc32(raw))))
    return out


_LINES = None


def fixture_lines():
    global _LINES
    if _LINES is None:
        _LINES = make_lines(reference_picture())
        assert len(_LINES) > 90
    return list(_LINES)


def seal(seq, kind, body):
    """A good line, as the device writes it."""
    head = "EMSHOT %04X %s %s" % (seq, kind, body)
    return "%s *%08X" % (head, zlib.crc32(head.encode()))


def damage(line):
    """The line with one character of its body changed (the checksum then fails)."""
    i = 20
    return line[:i] + ("A" if line[i] != "A" else "B") + line[i + 1 :]


class FakeDevice:
    """Stands in for the console: answers `ui shot` and the lines after it with what `script`
    (a function of the attempt number and the request) decides to send."""

    def __init__(self, lines, plan):
        self.lines = lines
        self.plan = plan
        self.shots = tdeck_shot.ShotLines()
        self.sent = []  # the console lines the host sent
        self.attempt = 0
        self.held = True

    def command(self, line, timeout=5.0):
        self.sent.append(line)
        if line == "ui shot":
            self.attempt += 1
            self.held = True
            for text in self.plan.first(self.attempt, self.lines):
                self.shots.put(text)
            return "OK shot requested"
        if line.startswith("ui shot resend "):
            if not self.held:
                return "ERR no picture"
            arg = line[len("ui shot resend ") :]
            for text in self.plan.again(self.attempt, arg, self.lines):
                self.shots.put(text)
            return "OK"
        if line == "ui shot done":
            self.held = False
            return "OK"
        return None


class Clean:
    def first(self, attempt, lines):
        return list(lines)

    def again(self, attempt, arg, lines):
        return []


def wanted(arg, n):
    """The sequence numbers of a resend argument (decimal, `3,5-9` or `all`)."""
    if arg == "all":
        return list(range(n))
    out = []
    for part in arg.split(","):
        a, _, b = part.partition("-")
        out.extend(range(int(a), int(b or a) + 1))
    return out


def take(dev, **kw):
    kw.setdefault("idle", 0.02)
    kw.setdefault("first", 0.1)
    kw.setdefault("total", 5.0)
    return tdeck_shot.take_shot(dev, **kw)


class Lines(unittest.TestCase):
    def test_the_reference_picture_decodes_to_a_whole_picture(self):
        raw, page = tdeck_shot.decode_transcript(fixture_lines())
        self.assertEqual(page, "apps")
        self.assertEqual(raw, b"".join(p.to_bytes(2, "big") for p in reference_picture()))

    def test_every_line_has_a_good_checksum(self):
        for i, l in enumerate(fixture_lines()):
            got = tdeck_shot.parse_line(l)
            self.assertIsNotNone(got, l)
            self.assertEqual(got[0], i)

    def test_log_text_in_front_of_a_line_is_ignored(self):
        l = fixture_lines()[3]
        self.assertEqual(tdeck_shot.parse_line("I (1234) wifi: scan " + l)[0], 3)
        self.assertEqual(tdeck_shot.parse_line(l + "\r")[0], 3)
        self.assertEqual(tdeck_shot.parse_line("EMSHOT in a log " + l)[0], 3)

    def test_log_text_in_the_middle_or_a_cut_damages_the_line(self):
        l = fixture_lines()[3]
        spliced = l[:30] + "I (5) x: y " + l[30:]
        self.assertIsNone(tdeck_shot.parse_line(spliced))
        asm = tdeck_shot.Assembler()
        asm.feed(fixture_lines()[0])
        self.assertFalse(asm.feed(spliced))
        self.assertEqual(asm.damaged, 1)
        self.assertNotIn(3, asm.chunks)
        self.assertIsNone(tdeck_shot.parse_line(l[:-3]))
        self.assertIsNone(tdeck_shot.parse_line(damage(l)))
        self.assertIsNone(tdeck_shot.parse_line("no mark here"))
        self.assertIsNone(tdeck_shot.parse_line(""))
        # A body that is changed with the checksum of the old one.
        self.assertIsNone(tdeck_shot.parse_line(l.replace(" D ", " E ")))

    def test_the_assembler_finds_what_is_missing(self):
        lines = fixture_lines()
        asm = tdeck_shot.Assembler()
        for i, l in enumerate(lines):
            if i in (5, 6, 7, 20):
                continue
            asm.feed(damage(l) if i == 9 else l)
        self.assertEqual(asm.damaged, 1)
        self.assertEqual(asm.missing(), [5, 6, 7, 9, 20])
        self.assertEqual(asm.resend_arg(), "5-7,9,20")
        self.assertFalse(asm.complete())
        with self.assertRaises(tdeck_shot.ShotError):
            asm.picture()

    def test_a_picture_in_any_order_with_repeats_is_the_same(self):
        lines = fixture_lines()
        want, _ = tdeck_shot.decode_transcript(lines)
        # The header first (what comes before it is not taken), then any order with repeats.
        shuffled = lines[:1] + lines[:0:-1] + lines[5:9]
        got, _ = tdeck_shot.decode_transcript(shuffled)
        self.assertEqual(got, want)

    def test_no_size_known_asks_for_all(self):
        asm = tdeck_shot.Assembler()
        asm.feed(fixture_lines()[4])
        self.assertIsNone(asm.missing())
        self.assertEqual(asm.resend_arg(), "all")

    def test_only_the_end_line_missing(self):
        lines = fixture_lines()
        asm = tdeck_shot.Assembler()
        for l in lines[:-1]:
            asm.feed(l)
        self.assertEqual(asm.missing(), [len(lines) - 1])

    def test_ranges_are_written_as_the_device_reads_them(self):
        self.assertEqual(tdeck_shot.ranges_text([3]), "3")
        self.assertEqual(tdeck_shot.ranges_text([1, 2, 3, 7, 9, 10]), "1-3,7,9-10")
        # Only RANGES_MAX ranges at a time.
        many = list(range(0, 80, 2))
        got = tdeck_shot.ranges_text(many)
        self.assertEqual(len(got.split(",")), tdeck_shot.RANGES_MAX)

    def test_a_wrong_picture_crc_is_refused(self):
        lines = fixture_lines()
        end = tdeck_shot.parse_line(lines[-1])
        body = end[2].rsplit("px_crc=", 1)[0] + "px_crc=00000000"
        lines[-1] = seal(end[0], "E", body)
        with self.assertRaises(tdeck_shot.ShotError) as e:
            tdeck_shot.decode_transcript(lines)
        self.assertIn("CRC", str(e.exception))

    def test_a_changed_chunk_with_a_good_line_checksum_is_caught_by_the_picture_crc(self):
        lines = fixture_lines()
        seq, kind, body = tdeck_shot.parse_line(lines[10])
        lines[10] = seal(seq, kind, "AAAA" + body[4:])
        with self.assertRaises(tdeck_shot.ShotError):
            tdeck_shot.decode_transcript(lines)

    def test_a_header_of_another_format_is_refused(self):
        lines = fixture_lines()
        seq, kind, body = tdeck_shot.parse_line(lines[0])
        for bad in (
            body.replace("rle565", "rle999"),
            body.replace("w=320", "w=321"),
            body.replace("h=240", "h=2400"),
            body.replace("chunk=72", "chunk=73"),
            body + " extra=1",
            body.replace("page=apps", "page=Apps!"),
            body.replace("page=apps", "page=" + "a" * 41),
            re.sub(r"lines=\d+", "lines=1", body),
            re.sub(r"bytes=\d+", "bytes=0", body),
            re.sub(r"bytes=\d+", "bytes=%d" % (96 * 1024 + 1), body),
        ):
            asm = tdeck_shot.Assembler()
            with self.assertRaises(tdeck_shot.ShotError, msg=bad):
                asm.feed(seal(seq, kind, bad))

    def test_an_end_line_that_does_not_match_the_header_is_refused(self):
        lines = fixture_lines()
        seq, kind, body = tdeck_shot.parse_line(lines[-1])
        n = len(lines) - 2
        for bad_seq, bad in (
            (seq, body.replace("lines=%d" % n, "lines=%d" % (n - 1))),
            (seq, re.sub(r"bytes=\d+", "bytes=1", body)),
            (seq, body.replace("px_crc=", "px_crc=0x")),
            (seq, body[:-1] + "g"),
            (seq, body.lower()),
            (seq + 1, body),
            (3, body),
        ):
            asm = tdeck_shot.Assembler()
            asm.feed(lines[0])
            with self.assertRaises(tdeck_shot.ShotError, msg=bad):
                asm.feed(seal(bad_seq, kind, bad))

    def test_a_data_line_out_of_bounds_is_refused(self):
        lines = fixture_lines()
        n = len(lines) - 2
        good = tdeck_shot.parse_line(lines[1])[2]
        for seq, body in (
            (n + 1, good),
            (n + 2, good),
            (1, good + good),  # too long
            (1, good[:-1]),  # not a whole number of Base64 groups
            (1, "!!!!"),
            (1, ""),
            (1, "A" * 100),
        ):
            asm = tdeck_shot.Assembler()
            asm.feed(lines[0])
            with self.assertRaises(tdeck_shot.ShotError, msg=(seq, body)):
                asm.feed(seal(seq, "D", body))

    def test_lines_before_the_first_header_are_ignored(self):
        lines = fixture_lines()
        asm = tdeck_shot.Assembler()
        # An older picture's data and end lines, and its refusal-free noise.
        self.assertFalse(asm.feed(lines[5]))
        self.assertFalse(asm.feed(lines[-1]))
        self.assertEqual((asm.chunks, asm.end), ({}, None))
        self.assertIsNone(asm.missing())
        for l in lines:
            asm.feed(l)
        self.assertTrue(asm.complete())

    def test_a_refusal_is_put_in_the_hosts_words(self):
        asm = tdeck_shot.Assembler()
        asm.feed(seal(0, "R", "ble-pin text of the device that is not shown"))
        self.assertEqual(asm.denied, ("R", "ble-pin", tdeck_shot.REASONS["ble-pin"]))
        for body, reason in (
            ("Evil\x1b[2J text", "'Evil\\x1b[2J'"),
            ("x" * 80 + " y", "'" + "x" * 40),
        ):
            asm = tdeck_shot.Assembler()
            asm.feed(seal(0, "R", body))
            kind, got, text = asm.denied
            self.assertNotIn("\x1b", got + text)
            self.assertTrue(got.startswith(reason[:20]), got)
            self.assertLessEqual(len(got), 42)
            self.assertTrue(text.isascii() and text.isprintable())

    def test_which_console_lines_are_picture_lines(self):
        l = fixture_lines()[3]
        self.assertTrue(tdeck_shot.is_shot_line(l))
        self.assertTrue(tdeck_shot.is_shot_line("I (5) log: " + l))
        # The start spliced over: still not for a log.
        self.assertTrue(tdeck_shot.is_shot_line("EMS" + "I (5) x: y " + l[20:]))
        for reply in ("  -> OK shot requested (the picture comes as lines of its own; a refusal as one)",
                      "  -> OK", "  -> ERR shot: no picture held; take one with `ui shot`",
                      "  -> ERR ui shot: (nothing) | resend <list or all> | done",
                      "I (1) ui: shot of page home: 12 coded bytes, 3 lines", ""):
            self.assertFalse(tdeck_shot.is_shot_line(reply), reply)

    def test_the_run_length_decoder_checks_its_input(self):
        n = 320 * 240
        flat = bytes([0xFF, 0x12, 0x34]) * (n // 129) + bytes([0x80 + (n % 129) - 2, 0x12, 0x34])
        self.assertEqual(tdeck_shot.decode_rle(flat), b"\x12\x34" * n)
        for bad in (b"", b"\x05\x00\x00", flat + b"\x00\x00\x00", flat[:-1], b"\x80\x00"):
            with self.assertRaises(tdeck_shot.ShotError):
                tdeck_shot.decode_rle(bad)

    def test_colours_and_byte_order(self):
        # Red, green, blue and white, high byte first.
        raw = bytes([0xF8, 0x00, 0x07, 0xE0, 0x00, 0x1F, 0xFF, 0xFF])
        self.assertEqual(
            tdeck_shot.rgb565_to_rgb8(raw),
            bytes([255, 0, 0, 0, 255, 0, 0, 0, 255, 255, 255, 255]),
        )
        # 0x8410: half grey with the expansion of the simulator.
        self.assertEqual(tdeck_shot.rgb565_to_rgb8(bytes([0x84, 0x10])), bytes([132, 130, 132]))


class Transfers(unittest.TestCase):
    def test_a_clean_transfer(self):
        dev = FakeDevice(fixture_lines(), Clean())
        raw, page = take(dev)
        self.assertEqual(page, "apps")
        self.assertEqual(dev.sent, ["ui shot", "ui shot done"])
        self.assertEqual(raw, tdeck_shot.decode_transcript(fixture_lines())[0])

    def test_log_lines_between_the_lines(self):
        class Noisy(Clean):
            def first(self, attempt, lines):
                out = []
                for i, l in enumerate(lines):
                    if i % 4 == 0:
                        out.append("I (99) mesh: rx 12 bytes")
                    out.append(("W (1) wifi: x " + l) if i % 3 == 0 else l)
                return out

        dev = FakeDevice(fixture_lines(), Noisy())
        raw, _ = take(dev)
        self.assertEqual(dev.sent, ["ui shot", "ui shot done"])
        self.assertEqual(len(raw), 320 * 240 * 2)

    def test_lost_and_damaged_lines_are_asked_for_again(self):
        class Lossy(Clean):
            def first(self, attempt, lines):
                out = []
                for i, l in enumerate(lines):
                    if i in (3, 4, 50):
                        continue  # lost
                    if i == 9:
                        l = damage(l)
                    if i == 30:
                        l = l[:25] + "I (5) log: spliced " + l[25:]
                    out.append(l)
                return out

            def again(self, attempt, arg, lines):
                return [lines[i] for i in wanted(arg, len(lines))]

        dev = FakeDevice(fixture_lines(), Lossy())
        raw, _ = take(dev)
        self.assertEqual(dev.sent, ["ui shot", "ui shot resend 3-4,9,30,50", "ui shot done"])
        self.assertEqual(raw, tdeck_shot.decode_transcript(fixture_lines())[0])

    def test_a_resend_that_is_damaged_again_is_asked_again(self):
        class Twice(Clean):
            def first(self, attempt, lines):
                return [l for i, l in enumerate(lines) if i != 7]

            def again(self, attempt, arg, lines):
                self.n = getattr(self, "n", 0) + 1
                return [damage(lines[7]) if self.n < 3 else lines[7]]

        dev = FakeDevice(fixture_lines(), Twice())
        take(dev)
        self.assertEqual(dev.sent.count("ui shot resend 7"), 3)

    def test_a_cut_transfer_is_asked_for_the_rest(self):
        class Cut(Clean):
            def first(self, attempt, lines):
                return lines[:60]  # the end of the lines never comes

            def again(self, attempt, arg, lines):
                return [lines[i] for i in wanted(arg, len(lines)) if i < len(lines)]

        dev = FakeDevice(fixture_lines(), Cut())
        raw, _ = take(dev)
        n = len(fixture_lines())
        self.assertEqual(dev.sent[1], "ui shot resend 60-%d" % (n - 1))
        self.assertEqual(len(raw), 320 * 240 * 2)

    def test_nothing_at_all_is_asked_for_with_all_then_started_again(self):
        class Silent(Clean):
            def first(self, attempt, lines):
                return [] if attempt == 1 else list(lines)

        dev = FakeDevice(fixture_lines(), Silent())
        dev.held = True
        raw, _ = take(dev, first=0.05)
        self.assertEqual(dev.sent[0], "ui shot")
        self.assertIn("ui shot resend all", dev.sent)
        self.assertEqual(len(raw), 320 * 240 * 2)

    def test_a_dropped_picture_is_taken_again_from_the_start(self):
        class Dropped(Clean):
            def first(self, attempt, lines):
                return [] if attempt == 1 else list(lines)

        class Dev(FakeDevice):
            def command(self, line, timeout=5.0):
                if line == "ui shot" and self.attempt == 0:
                    self.sent.append(line)
                    self.attempt = 1
                    self.held = False  # the picture timed out in the device
                    return "OK shot requested"
                return super().command(line, timeout)

        dev = Dev(fixture_lines(), Dropped())
        raw, _ = take(dev, first=0.05)
        self.assertEqual(dev.sent[:3], ["ui shot", "ui shot resend all", "ui shot"])
        self.assertEqual(len(raw), 320 * 240 * 2)

    def test_a_wrong_picture_is_taken_again_then_given_up(self):
        lines = fixture_lines()
        seq, kind, body = tdeck_shot.parse_line(lines[10])
        bad = list(lines)
        bad[10] = seal(seq, kind, "AAAA" + body[4:])

        class Once(Clean):
            def first(self, attempt, lines_):
                return bad if attempt == 1 else lines

        dev = FakeDevice(lines, Once())
        raw, _ = take(dev)
        self.assertEqual(dev.sent.count("ui shot"), 2)

        class Always(Clean):
            def first(self, attempt, lines_):
                return bad

        dev = FakeDevice(lines, Always())
        with self.assertRaises(tdeck_shot.ShotError) as e:
            take(dev, tries=2)
        self.assertEqual(dev.sent.count("ui shot"), 2)
        self.assertIn("CRC", str(e.exception))

    def test_a_lost_picture_gives_up_after_the_tries(self):
        class Never(Clean):
            def first(self, attempt, lines):
                return lines[:5]

        dev = FakeDevice(fixture_lines(), Never())
        with self.assertRaises(tdeck_shot.ShotError):
            take(dev, tries=2, rounds=2)

    def test_a_refusal_is_reported_and_not_retried(self):
        for kind, text in (("R", "passphrase the backup passphrase page can show the words"),
                           ("R", "ble-pin the Bluetooth PIN can be on this page"),
                           ("R", "update-page the update page can show the web upload code"),
                           ("R", "update-sheet the update sheet shows the update host"),
                           ("R", "qr-code the QR code carries the web upload code")):
            class Deny(Clean):
                def first(self, attempt, lines, text=text, kind=kind):
                    return ["I (1) x: y", seal(0, kind, text)]

            dev = FakeDevice(fixture_lines(), Deny())
            with self.assertRaises(tdeck_shot.ShotRefused) as e:
                take(dev)
            self.assertEqual(e.exception.reason, text.split()[0])
            self.assertIn("refused (%s): %s" % (text.split()[0], tdeck_shot.REASONS[text.split()[0]]),
                          str(e.exception))
            self.assertEqual(dev.sent, ["ui shot"])

    def test_not_available_when_an_app_has_the_display(self):
        class App(Clean):
            def first(self, attempt, lines):
                return [seal(0, "N", "app not available: an app has the display")]

        dev = FakeDevice(fixture_lines(), App())
        with self.assertRaises(tdeck_shot.ShotRefused) as e:
            take(dev)
        self.assertTrue(str(e.exception).startswith("not available"))
        self.assertEqual(dev.sent, ["ui shot"])

    def test_a_refusal_in_the_middle_of_a_transfer_is_reported(self):
        class Cut(Clean):
            def first(self, attempt, lines):
                return lines[:20] + [seal(0, "R", "passphrase the backup passphrase page")]

        dev = FakeDevice(fixture_lines(), Cut())
        with self.assertRaises(tdeck_shot.ShotRefused) as e:
            take(dev)
        self.assertEqual(e.exception.kind, "R")
        self.assertIn("refused (passphrase)", str(e.exception))
        self.assertEqual(dev.sent, ["ui shot"])

    def test_a_refusal_before_the_error_of_a_resend_is_final(self):
        class Dev(FakeDevice):
            def command(self, line, timeout=5.0):
                if line.startswith("ui shot resend"):
                    self.sent.append(line)
                    # The page turned secret: its line comes, then the answer to the resend.
                    self.shots.put(seal(0, "R", "passphrase the backup passphrase page"))
                    return "ERR shot: no picture held; take one with `ui shot`"
                return super().command(line, timeout)

        class Cut(Clean):
            def first(self, attempt, lines):
                return lines[:20]

        dev = Dev(fixture_lines(), Cut())
        with self.assertRaises(tdeck_shot.ShotRefused) as e:
            take(dev)
        self.assertEqual(e.exception.reason, "passphrase")
        self.assertEqual(dev.sent.count("ui shot"), 1)

    def test_a_done_that_is_lost_is_retried_then_warned_about_and_the_picture_kept(self):
        class Dev(FakeDevice):
            def command(self, line, timeout=5.0):
                if line == "ui shot done":
                    self.sent.append(line)
                    return "ERR shot: busy, try again"
                return super().command(line, timeout)

        said = []
        dev = Dev(fixture_lines(), Clean())
        raw, page = take(dev, say=said.append)
        self.assertEqual(page, "apps")
        self.assertEqual(dev.sent.count("ui shot done"), 3)
        self.assertTrue(any("warning" in t for t in said))

        class Once(FakeDevice):
            n = 0

            def command(self, line, timeout=5.0):
                if line == "ui shot done":
                    self.sent.append(line)
                    self.n += 1
                    return "ERR busy" if self.n == 1 else "OK"
                return super().command(line, timeout)

        said = []
        dev = Once(fixture_lines(), Clean())
        take(dev, say=said.append)
        self.assertEqual(dev.sent.count("ui shot done"), 2)
        self.assertFalse(any("warning" in t for t in said))

    def test_a_console_that_does_not_answer_or_says_error(self):
        class Dev(FakeDevice):
            def command(self, line, timeout=5.0):
                self.sent.append(line)
                return None if len(self.sent) == 1 else "ERR busy"

        dev = Dev(fixture_lines(), Clean())
        with self.assertRaises(tdeck_shot.ShotError):
            take(dev, tries=3)
        self.assertEqual(dev.sent, ["ui shot"] * 3)

    def test_no_picture_data_reaches_the_say_function(self):
        said = []
        dev = FakeDevice(fixture_lines(), Clean())
        take(dev, say=said.append)
        text = "\n".join(said)
        self.assertNotIn("EMSHOT", text)
        self.assertNotIn(fixture_lines()[1][14:40], text)


class Files(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.mkdtemp(prefix="test-shot-")

    def tearDown(self):
        shutil.rmtree(self.tmp, ignore_errors=True)

    def test_the_png_is_whole_private_and_alone(self):
        raw, _ = tdeck_shot.decode_transcript(fixture_lines())
        path = os.path.join(self.tmp, "out.png")
        tdeck_shot.write_png(path, raw)
        self.assertEqual(os.listdir(self.tmp), ["out.png"])
        self.assertEqual(stat.S_IMODE(os.stat(path).st_mode), 0o600)
        with open(path, "rb") as f:
            data = f.read()
        self.assertTrue(data.startswith(b"\x89PNG\r\n\x1a\n"))
        # Read it back: IHDR, then the rows without a filter.
        self.assertEqual(data[16:24], (320).to_bytes(4, "big") + (240).to_bytes(4, "big"))
        idat = data.index(b"IDAT")
        n = int.from_bytes(data[idat - 4 : idat], "big")
        rows = zlib.decompress(data[idat + 4 : idat + 4 + n])
        self.assertEqual(len(rows), 240 * (1 + 320 * 3))
        rgb = tdeck_shot.rgb565_to_rgb8(raw)
        self.assertEqual(rows[1 : 1 + 320 * 3], rgb[: 320 * 3])
        self.assertEqual(data[-12:-8], (0).to_bytes(4, "big"))

    def test_nothing_is_left_when_writing_fails(self):
        raw = b"\x00" * (320 * 240 * 2)
        # No folder: nothing to write into.
        with self.assertRaises(OSError):
            tdeck_shot.write_png(os.path.join(self.tmp, "no-dir", "x.png"), raw)
        self.assertEqual(os.listdir(self.tmp), [])
        # A whole image, and the last step (the rename) fails: no temporary file stays.
        real = os.replace

        def broken(src, dst):
            raise OSError("no rename")

        os.replace = broken
        try:
            with self.assertRaises(OSError):
                tdeck_shot.write_png(os.path.join(self.tmp, "x.png"), raw)
        finally:
            os.replace = real
        self.assertEqual(os.listdir(self.tmp), [])

    def test_the_folder_is_resolved_once_and_a_final_link_is_replaced(self):
        real = os.path.join(self.tmp, "real")
        sub = os.path.join(real, "sub")
        os.makedirs(sub)
        os.symlink(sub, os.path.join(self.tmp, "link"))
        # `link/..` is `real`, not the folder above the link's own place.
        got = tdeck_shot.check_output(os.path.join(self.tmp, "link", "..", "p.png"), allow_git=True)
        self.assertEqual(got, os.path.join(os.path.realpath(real), "p.png"))
        raw = b"\x00" * (320 * 240 * 2)
        target = os.path.join(self.tmp, "secret.txt")
        with open(target, "w") as f:
            f.write("keep")
        os.symlink(target, os.path.join(real, "out.png"))
        tdeck_shot.write_png(os.path.join(self.tmp, "link", "..", "out.png"), raw)
        self.assertFalse(os.path.islink(os.path.join(real, "out.png")))
        with open(target) as f:
            self.assertEqual(f.read(), "keep")
        self.assertEqual(sorted(os.listdir(real)), ["out.png", "sub"])
        for bad in ("", ".", ".."):
            with self.assertRaises(tdeck_shot.ShotError):
                tdeck_shot.resolve_path(os.path.join(self.tmp, bad))

    def test_default_names_are_reserved_and_never_meet(self):
        old = os.environ.get("XDG_RUNTIME_DIR")
        os.environ["XDG_RUNTIME_DIR"] = self.tmp
        try:
            paths = [tdeck_shot.default_path() for _ in range(5)]
        finally:
            if old is None:
                del os.environ["XDG_RUNTIME_DIR"]
            else:
                os.environ["XDG_RUNTIME_DIR"] = old
        self.assertEqual(len(set(paths)), 5)
        for p in paths:
            self.assertEqual(os.path.getsize(p), 0)
            self.assertEqual(stat.S_IMODE(os.stat(p).st_mode), 0o600)

    @unittest.skipUnless(shutil.which("git"), "git is needed")
    def test_git_that_cannot_answer_is_not_a_no(self):
        subprocess.run(["git", "init", "-q", self.tmp], check=True)
        sub = os.path.join(self.tmp, "sub")
        os.mkdir(sub)
        # GIT_DIR must not mislead: a folder outside any tree is still outside.
        other = tempfile.mkdtemp(prefix="test-shot-other-")
        old = os.environ.get("GIT_DIR")
        os.environ["GIT_DIR"] = os.path.join(self.tmp, ".git")
        try:
            self.assertFalse(tdeck_shot.inside_git(other))
            self.assertTrue(tdeck_shot.inside_git(sub))
        finally:
            shutil.rmtree(other, ignore_errors=True)
            if old is None:
                del os.environ["GIT_DIR"]
            else:
                os.environ["GIT_DIR"] = old
        # Git cannot run: inside a tree that is "could not check", never "outside".
        real_run = subprocess.run

        def no_git(*a, **kw):
            raise FileNotFoundError("git")

        subprocess.run = no_git
        try:
            with self.assertRaises(tdeck_shot.ShotError) as e:
                tdeck_shot.inside_git(sub)
            self.assertIn("cannot tell", str(e.exception))
            with self.assertRaises(tdeck_shot.ShotError):
                tdeck_shot.check_output(os.path.join(sub, "p.png"))
            # --allow-git goes on without asking.
            tdeck_shot.check_output(os.path.join(sub, "p.png"), allow_git=True)
        finally:
            subprocess.run = real_run

    def test_without_a_git_folder_above_git_is_not_needed(self):
        real_run = subprocess.run

        def no_git(*a, **kw):
            raise FileNotFoundError("git")

        subprocess.run = no_git
        try:
            self.assertFalse(tdeck_shot.inside_git(self.tmp))
            tdeck_shot.check_output(os.path.join(self.tmp, "p.png"))
        finally:
            subprocess.run = real_run

    def test_the_default_folder_is_private_and_outside_git(self):
        old = os.environ.get("XDG_RUNTIME_DIR")
        os.environ["XDG_RUNTIME_DIR"] = self.tmp
        try:
            d = tdeck_shot.default_dir()
            self.assertTrue(d.startswith(self.tmp))
            self.assertEqual(stat.S_IMODE(os.stat(d).st_mode), 0o700)
            self.assertTrue(tdeck_shot.default_path().endswith(".png"))
            self.assertFalse(tdeck_shot.inside_git(d))
            # Inside a work tree it is refused.
            if shutil.which("git"):
                subprocess.run(["git", "init", "-q", self.tmp], check=True)
                with self.assertRaises(tdeck_shot.ShotError):
                    tdeck_shot.default_dir()
        finally:
            if old is None:
                del os.environ["XDG_RUNTIME_DIR"]
            else:
                os.environ["XDG_RUNTIME_DIR"] = old

    def test_a_folder_that_is_not_ours_or_is_a_link_is_not_used(self):
        old = os.environ.get("XDG_RUNTIME_DIR")
        os.environ["XDG_RUNTIME_DIR"] = self.tmp
        try:
            elsewhere = tempfile.mkdtemp(prefix="test-shot-other-")
            try:
                os.symlink(elsewhere, os.path.join(self.tmp, "embermesh-shots-%d" % os.getuid()))
                d = tdeck_shot.default_dir()
                self.assertNotEqual(os.path.realpath(d), os.path.realpath(elsewhere))
                self.assertFalse(os.path.islink(d))
                self.assertEqual(stat.S_IMODE(os.stat(d).st_mode), 0o700)
                self.assertEqual(os.stat(d).st_uid, os.getuid())
                shutil.rmtree(d, ignore_errors=True)
            finally:
                shutil.rmtree(elsewhere, ignore_errors=True)
        finally:
            if old is None:
                del os.environ["XDG_RUNTIME_DIR"]
            else:
                os.environ["XDG_RUNTIME_DIR"] = old

    @unittest.skipUnless(shutil.which("git"), "git is needed")
    def test_a_path_inside_a_git_tree_is_refused_unless_allowed(self):
        subprocess.run(["git", "init", "-q", self.tmp], check=True)
        path = os.path.join(self.tmp, "p.png")
        with self.assertRaises(tdeck_shot.ShotError) as e:
            tdeck_shot.check_output(path)
        self.assertIn("--allow-git", str(e.exception))
        tdeck_shot.check_output(path, allow_git=True)
        with self.assertRaises(tdeck_shot.ShotError):
            tdeck_shot.check_output(os.path.join(self.tmp, "no-dir", "p.png"), allow_git=True)

    def test_a_write_that_fails_is_a_message_and_exit_1(self):
        whole = os.path.join(self.tmp, "whole.txt")
        with open(whole, "w") as f:
            f.write("\r\n".join(fixture_lines()) + "\r\n")
        # The target is a folder: the file cannot be put there.
        target = os.path.join(self.tmp, "dir.png")
        os.mkdir(target)
        p = subprocess.run(
            [sys.executable, "-I", os.path.join(HERE, "tdeck_shot.py"), "decode", whole, target],
            capture_output=True,
            text=True,
        )
        self.assertEqual(p.returncode, 1)
        self.assertIn("tdeck_shot.py:", p.stderr)
        self.assertNotIn("Traceback", p.stderr)

    def test_the_command_line_decoder(self):
        out = os.path.join(self.tmp, "o.png")
        whole = os.path.join(self.tmp, "whole.txt")
        with open(whole, "w") as f:
            f.write("\r\n".join(fixture_lines()) + "\r\n")
        p = subprocess.run(
            [sys.executable, "-I", os.path.join(HERE, "tdeck_shot.py"), "decode", whole, out],
            capture_output=True,
            text=True,
        )
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertTrue(os.path.getsize(out) > 1000)
        refused = os.path.join(self.tmp, "r.txt")
        with open(refused, "w") as f:
            f.write(seal(0, "R", "ble-pin the Bluetooth PIN can be on this page") + "\r\n")
        p = subprocess.run(
            [sys.executable, "-I", os.path.join(HERE, "tdeck_shot.py"), "decode", refused, out + "2"],
            capture_output=True,
            text=True,
        )
        self.assertEqual(p.returncode, 3)
        self.assertIn("refused (ble-pin)", p.stderr)
        self.assertFalse(os.path.exists(out + "2"))


class ConsoleReader(unittest.TestCase):
    """The console reader keeps picture lines out of the log and the line list."""

    def test_picture_lines_never_reach_the_log(self):
        tmp = tempfile.mkdtemp(prefix="test-shot-")
        try:
            con = tdeck_ota.Console.__new__(tdeck_ota.Console)
            con.log = open(os.path.join(tmp, "console.log"), "ab", buffering=0)
            con.lines = []
            con.shots = tdeck_shot.ShotLines()
            import threading

            con.cv = threading.Condition()
            lines = fixture_lines()[:5]
            parts = [b"  -> OK", b"I (1) x: hello"] + [l.encode() for l in lines] + [b"ver"]
            con._take_lines([p + b"\r" for p in parts], 1.0)
            con.log.close()
            with open(os.path.join(tmp, "console.log"), "rb") as f:
                log = f.read()
            self.assertIn(b"hello", log)
            self.assertNotIn(b"EMSHOT", log)
            self.assertNotIn(lines[1].encode()[14:40], log)
            self.assertEqual([l for _, l in con.lines], ["  -> OK", "I (1) x: hello", "ver"])
            self.assertEqual(con.shots.take(0.01), lines)
        finally:
            shutil.rmtree(tmp, ignore_errors=True)


if __name__ == "__main__":
    unittest.main()
