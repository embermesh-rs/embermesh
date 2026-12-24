#!/usr/bin/env python3
"""Tests of check-image-versions.py: python3 -I .github/scripts/test_check_image_versions.py

The images are made here, small, in each format a release has.
"""
import contextlib
import importlib.util
import io
import os
import tempfile
import unittest
import zipfile

HERE = os.path.dirname(os.path.abspath(__file__))
spec = importlib.util.spec_from_file_location("check", os.path.join(HERE, "check-image-versions.py"))
check = importlib.util.module_from_spec(spec)
spec.loader.exec_module(check)

RC, FINAL = "v1.19.0.1-rc.8", "v1.19.0.1"


def le(*words):
    return b"".join(w.to_bytes(4, "little") for w in words)


def nrf(tag, after=b"\0rest"):
    """The memory of an nRF image, with the text across a UF2 block and a hex record."""
    return b"\xff" * 250 + b"EmberMesh " + tag.encode() + after + b"\x01" * 300


def uf2(memory, start=0x27000):
    parts = [memory[i : i + 256] for i in range(0, len(memory), 256)]
    return b"".join(
        le(0x0A324655, 0x9E5D5157, 0x2000, start + 256 * n, len(p), n, len(parts), 0xADA52840)
        + p.ljust(476, b"\0") + le(0x0AB16F30) for n, p in enumerate(parts))


def intel_hex(memory, start=0x27000):
    def record(at, kind, body):
        r = bytes([len(body), *at.to_bytes(2, "big"), kind]) + body
        return f":{(r + bytes([-sum(r) % 256])).hex().upper()}\r\n"
    out = record(0, 4, (start >> 16).to_bytes(2, "big"))
    out += "".join(record((start & 0xFFFF) + i, 0, memory[i : i + 16]) for i in range(0, len(memory), 16))
    return (out + record(0, 1, b"")).encode()


def dfu_zip(memory, names=("app.bin",)):
    out = io.BytesIO()
    with zipfile.ZipFile(out, "w") as z:
        z.writestr("manifest.json", "{}")
        for name in names:
            z.writestr(name, memory)
    return out.getvalue()


def esp_app(tag, said=None):
    """An ESP32-S3 app image whose descriptor has the version of `tag` and its text `said`."""
    desc = le(0xABCD5432, 0, 0, 0) + tag[1:].encode().ljust(32, b"\0")
    return b"\xe9" + bytes(31) + desc.ljust(256, b"\0") + b"EmberMesh " + (said or tag).encode() + b"\0"


def merged(app, subtype=0x10):
    table = (b"\xaa\x50\x01\x02" + le(0x9000, 0x4000) + bytes(20)
             + b"\xaa\x50\x00" + bytes([subtype]) + le(0x10000, 0x1C6000) + bytes(20))
    return (b"\xe9" + bytes(0x7FFF) + table).ljust(0x10000, b"\xff") + app


def ota(tag, app):
    head = b"EMBEROTA\x01\0\0\0" + b"xiao-esp32s3".ljust(16, b"\0") + b"companion".ljust(16, b"\0")
    return (head + tag.encode().ljust(16, b"\0")).ljust(160, b"\0") + app


def every_image(tag):
    return {
        "xiao_nrf52840_companion.uf2": uf2(nrf(tag)),
        "xiao_nrf52840_companion-ota.zip": dfu_zip(nrf(tag)),
        "xiao_nrf54l15_companion.hex": intel_hex(nrf(tag)),
        "xiao_nrf54l15_companion.elf": b"\x7fELF" + nrf(tag),
        "xiao_esp32s3_companion.bin": esp_app(tag),
        "xiao_esp32s3_companion-merged.bin": merged(esp_app(tag)),
        "xiao_esp32s3_companion.ota": ota(tag, esp_app(tag)),
    }


class CheckImageVersions(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.dir = tmp.name

    def write(self, files):
        for name, data in files.items():
            with open(os.path.join(self.dir, name), "wb") as f:
                f.write(data)

    def run_check(self, *args):
        out = io.StringIO()
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(out):
            status = check.main(["check-image-versions.py", *args])
        return status, out.getvalue()

    def refused(self, name, data, why, tag=RC):
        self.write({name: data})
        status, out = self.run_check(tag, os.path.join(self.dir, name))
        self.assertEqual(status, 1, out)
        self.assertIn("::error::", out)
        self.assertIn(why, out)

    def test_every_format_with_the_number_of_its_tag_passes(self):
        for tag in (RC, FINAL, "v1.19.0.1-rc.10"):
            files = every_image(tag)
            # As in dist/: files that hold no version are left out of a directory.
            self.write({**files, "SHA256SUMS": b"", "LICENSE-lua.txt": b"", f"embermesh-tools-{tag}.tar.gz": b""})
            status, out = self.run_check(tag, self.dir)
            self.assertEqual(status, 0, out)
            self.assertEqual(out.count("ok "), len(files), out)

    def test_every_format_with_another_number_is_refused(self):
        for built, tag in ((FINAL, RC), (RC, FINAL), ("v1.19.0.1-rc.7", RC),
                           ("v1.19.0.1-rc.1", "v1.19.0.1-rc.10"), ("v1.19.0.1-rc.10", "v1.19.0.1-rc.1"),
                           ("v1.19.0.2-rc.8", RC)):
            for name, data in every_image(built).items():
                with self.subTest(name=name, built=built, tag=tag):
                    self.refused(name, data, built, tag=tag)

    def test_one_wrong_image_fails_the_directory(self):
        self.write(every_image(RC))
        self.write({"heltec_t1_sensor.uf2": uf2(nrf(FINAL))})
        status, out = self.run_check(RC, self.dir)
        self.assertEqual(status, 1)
        self.assertEqual(out.count("::error::"), 1, out)
        self.assertIn("heltec_t1_sensor.uf2: does not report v1.19.0.1-rc.8 (text 1: v1.19.0.1)", out)

    def test_every_place_in_an_esp_image_counts(self):
        name = "xiao_esp32s3_companion.ota"
        self.refused(name, ota(FINAL, esp_app(RC)), "(OTA header: v1.19.0.1)")
        self.refused(name, ota(RC, esp_app(FINAL, said=RC)), "(app descriptor: v1.19.0.1)")
        self.refused(name, ota(RC, esp_app(RC, said=FINAL)), "(text 1: v1.19.0.1)")

    def test_an_image_without_a_version_is_refused(self):
        self.refused("a_companion.uf2", uf2(bytes(600)), "holds no EmberMesh version")
        self.refused("a_companion.elf", b"\x7fELF", "holds no EmberMesh version")
        self.refused("a_companion.bin", bytes(400), "no app descriptor")
        self.refused("a_companion-merged.bin", bytes(0x11000), "no app slot")
        self.refused("a_companion-merged.bin", merged(esp_app(RC), subtype=0x11), "no app slot")

    def test_a_damaged_file_is_refused(self):
        self.refused("a.uf2", b"", "not a UF2 file")
        self.refused("a.uf2", uf2(nrf(RC))[:-1], "not a UF2 file")
        self.refused("a.uf2", bytes(512), "UF2 block 0 is damaged")
        self.refused("a.hex", b":00000001FE\n", "line 1 is not an Intel HEX record")
        self.refused("a.hex", b"\xff", "a.hex")
        self.refused("a-ota.zip", b"PK", "a-ota.zip")
        self.refused("a-ota.zip", dfu_zip(nrf(RC), ("a.bin", "b.bin")), "2 .bin files")
        self.refused("a.ota", b"EMBER", "not an OTA package")
        self.refused("a.ota", ota(RC, b""), "too short")
        self.refused("a.bin", b"\xe9", "too short")

    def test_no_text_is_read_across_a_gap(self):
        a, b = uf2(b"EmberMesh v1.19.0.1"), uf2(b"-rc.8\0", start=0x40000)
        self.refused("a.uf2", a + b, "text 1: v1.19.0.1)")

    def test_no_image_or_a_bad_tag_is_an_error(self):
        self.write({"SHA256SUMS": b""})
        self.assertEqual(self.run_check(RC, self.dir)[0], 1)
        self.assertEqual(self.run_check(RC, os.path.join(self.dir, "SHA256SUMS"))[0], 1)
        self.assertEqual(self.run_check(RC, os.path.join(self.dir, "missing.uf2"))[0], 1)
        self.write(every_image(RC))
        for tag in ("", "1.19.0.1-rc.8", "v1.19.0", "v1.19.0.1-rc", "main"):
            self.assertEqual(self.run_check(tag, self.dir)[0], 1, tag)
        self.assertEqual(self.run_check(RC)[0], 2)


if __name__ == "__main__":
    unittest.main()
