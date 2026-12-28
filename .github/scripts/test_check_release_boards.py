#!/usr/bin/env python3
"""Tests for check-release-boards.py (standard library only).

    python3 -I .github/scripts/test_check_release_boards.py
"""

import contextlib
import importlib.util
import io
import json
import os
import subprocess
import sys
import tempfile
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
SCRIPT = os.path.join(HERE, "check-release-boards.py")

spec = importlib.util.spec_from_file_location("check_release_boards", SCRIPT)
crb = importlib.util.module_from_spec(spec)
spec.loader.exec_module(crb)  # importing must not run main()

TAG = "v1.19.0.1-rc.1"


def boards_doc():
    """A small `cargo xtask list --json` document with one board of each status and chip."""
    boards = [
        {"name": "xiao-nrf52840", "alias": "xiao", "title": "Seeed XIAO nRF52840", "chip": "nrf52840", "status": "released"},
        {"name": "rak4631", "alias": "rak4631", "title": "RAK4631 WisBlock", "chip": "nrf52840", "status": "released"},
        {"name": "xiao-nrf54l15", "alias": "xiao54", "title": "Seeed XIAO nRF54L15", "chip": "nrf54l15", "status": "released"},
        {"name": "ablabs-xiao-nrf54l15-lr2021", "alias": "xiao54lr", "title": "AB Labs XIAO LR2021 carrier",
         "chip": "nrf54l15", "status": "unreleased"},
        {"name": "rak3112", "alias": "rak3112", "title": "RAK3112", "chip": "esp32s3", "status": "untested"},
    ]
    img = lambda board, role, b, release=True: {"board": board, "role": role, "bin": b, "shipped": True, "release": release}
    images = [
        img("xiao-nrf52840", "repeater", "xiao_nrf52840_repeater"),
        img("xiao-nrf52840", "repeater-bridge-rs232", "xiao_nrf52840_repeater_bridge_rs232"),
        img("xiao-nrf52840", "maint", "xiao_nrf52840_maint", release=False),
        img("rak4631", "companion", "rak4631_companion"),
        img("xiao-nrf54l15", "kiss", "xiao_nrf54l15_kiss"),
        img("ablabs-xiao-nrf54l15-lr2021", "companion", "ablabs_xiao_nrf54l15_lr2021_companion"),
        img("rak3112", "observer", "rak3112_observer"),
        img("rak3112", "sensor", "rak3112_sensor"),
    ]
    return {"format": 1, "boards": boards, "images": images}




def pub(stem, suffix, tag=TAG):
    """The name a release publishes an image under."""
    return f"{stem}-{tag}{suffix}"


GOOD = [pub("xiao_nrf52840_repeater", ".uf2"), pub("xiao_nrf52840_repeater", "-ota.zip"),
        pub("rak4631_companion", ".uf2"), pub("rak4631_companion", "-ota.zip"),
        pub("xiao_nrf54l15_kiss", ".hex"), pub("xiao_nrf54l15_kiss", ".elf"),
        pub("rak3112_observer", "-merged.bin"), pub("rak3112_observer", ".ota"),
        pub("rak3112_sensor", "-merged.bin"),
        "LICENSE", "THIRD_PARTY_NOTICES.txt", "LICENSE-lua.txt",
        f"embermesh-nrf54-tools-{TAG}.tar.gz", f"embermesh-tools-{TAG}.tar.gz"]


class Base(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.boards = os.path.join(self.tmp.name, "boards.json")
        self.dist = os.path.join(self.tmp.name, "dist")
        os.mkdir(self.dist)
        self.write_boards(boards_doc())
        self.make_dist(GOOD)

    def write_boards(self, doc):
        with open(self.boards, "w", encoding="utf-8") as f:
            json.dump(doc, f)

    def make_dist(self, names, sums=None):
        for n in names:
            with open(os.path.join(self.dist, n), "wb") as f:
                f.write(n.encode())
        with open(os.path.join(self.dist, "SHA256SUMS"), "w", encoding="utf-8") as f:
            for n in sorted(names if sums is None else sums):
                f.write(f"{'0' * 64}  {n}\n")

    def add(self, name):
        names = sorted(set(os.listdir(self.dist)) - {"SHA256SUMS"} | {name})
        self.make_dist(names)

    def problems(self):
        return crb.check(self.boards, self.dist, TAG)


class Check(Base):
    def test_a_good_release_passes(self):
        self.assertEqual(self.problems(), [])

    def test_released_and_untested_boards_are_allowed(self):
        releasable = crb.load_boards(self.boards)
        for name in GOOD:
            self.assertIsNone(crb.check_name(name, releasable, TAG), name)

    def refused(self, name, needle=None):
        self.add(name)
        problems = self.problems()
        self.assertTrue(any(name in p for p in problems), problems)
        if needle:
            self.assertTrue(any(needle in p for p in problems), problems)

    def test_unreleased_board_is_refused(self):
        self.refused(pub("ablabs_xiao_nrf54l15_lr2021_companion", ".hex"))

    def test_bridge_is_refused_even_if_the_table_releases_it(self):
        self.refused(pub("xiao_nrf52840_repeater_bridge_rs232", ".uf2"))

    def test_tool_and_debug_images_are_refused(self):
        for name in (pub("xiao_nrf52840_maint", "-ota.zip"), "xiao_nrf52840_WIPE-identity-and-contacts.uf2",
                     pub("xiao_nrf54l15_kiss-dev", ".hex"), pub("p256_selftest", ".uf2"),
                     pub("rak3112_observer", ".bin"), pub("rak3112_observer", ".elf"),
                     "manifest.json", "notes.md", "gdfu-LICENSE.txt"):
            with self.subTest(name=name):
                self.refused(name)
                os.remove(os.path.join(self.dist, name))

    def test_wrong_suffix_for_the_chip_is_refused(self):
        self.refused(pub("rak4631_companion", ".ota"), "nrf52840")
        os.remove(os.path.join(self.dist, pub("rak4631_companion", ".ota")))
        self.refused(pub("rak3112_observer", ".uf2"), "esp32s3")

    def test_an_image_without_a_version_is_refused(self):
        for name in ("rak4631_companion.uf2", "rak4631_companion-ota.zip", "rak3112_observer-merged.bin"):
            with self.subTest(name=name):
                self.refused(name, "carries its tag")
                os.remove(os.path.join(self.dist, name))

    def test_an_image_of_another_tag_is_refused(self):
        # A final and its candidate are different releases, whichever is being published.
        for tag in ("v1.19.0.1", "v1.19.0.1-rc.2", "v0.0.0.0"):
            with self.subTest(tag=tag):
                name = pub("rak4631_companion", ".uf2", tag)
                self.refused(name, "carries its tag")
                os.remove(os.path.join(self.dist, name))
        releasable = crb.load_boards(self.boards)
        rc = pub("rak4631_companion", ".uf2", "v1.19.0.1-rc.1")
        self.assertIsNotNone(crb.check_name(rc, releasable, "v1.19.0.1"))

    def test_bundles_of_another_tag_are_refused(self):
        self.refused("embermesh-tools-v0.0.0.0-rc.1.tar.gz")

    def test_a_subdirectory_is_refused(self):
        os.mkdir(os.path.join(self.dist, "tools"))
        self.assertTrue(any("tools/" in p for p in self.problems()))

    def test_sha256sums_naming_a_missing_or_refused_file(self):
        self.make_dist(GOOD, GOOD + [pub("rak3112_kiss", "-merged.bin")])
        problems = self.problems()
        self.assertTrue(any(pub("rak3112_kiss", "-merged.bin") in p and "not a file" in p for p in problems), problems)
        self.assertTrue(any(p.startswith("in SHA256SUMS:") for p in problems), problems)

    def test_missing_sha256sums(self):
        os.remove(os.path.join(self.dist, "SHA256SUMS"))
        self.assertTrue(any("no SHA256SUMS" in p for p in self.problems()))


class Boards(Base):
    def refused(self, mutate, needle):
        doc = boards_doc()
        mutate(doc)
        self.write_boards(doc)
        with self.assertRaises(crb.Refused) as cm:
            self.problems()
        self.assertIn(needle, str(cm.exception))

    def test_unknown_status_is_refused(self):
        self.refused(lambda d: d["boards"][1].update(status="beta"), "unknown status")

    def test_unknown_chip_is_refused(self):
        self.refused(lambda d: d["boards"][1].update(chip="rp2040"), "unknown chip")

    def test_bad_documents_are_refused(self):
        self.refused(lambda d: d.update(format=2), "format")
        self.refused(lambda d: d.update(images={}), "lists")
        self.refused(lambda d: d["boards"][0].pop("status"), "status")
        self.refused(lambda d: d["boards"].append(dict(d["boards"][0])), "twice")
        self.refused(lambda d: d["images"][0].update(release="yes"), "bool release")
        self.refused(lambda d: d["images"][0].update(board="nope"), "unknown board")

    def test_not_json(self):
        with open(self.boards, "w", encoding="utf-8") as f:
            f.write("not json")
        with self.assertRaises(crb.Refused):
            self.problems()

    def test_unreleased_image_of_a_released_board_is_refused(self):
        doc = boards_doc()
        doc["images"][0]["release"] = False
        self.write_boards(doc)
        self.assertTrue(any(pub("xiao_nrf52840_repeater", ".uf2") in p for p in self.problems()))


class Main(Base):
    def run_script(self, *args):
        return subprocess.run([sys.executable, "-I", SCRIPT, *args], capture_output=True, text=True, check=False)

    def test_pass_exits_0(self):
        r = self.run_script(self.boards, self.dist, TAG)
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
        self.assertNotIn("::error::", r.stdout)

    def test_failure_prints_errors_and_exits_1(self):
        self.add(pub("ablabs_xiao_nrf54l15_lr2021_companion", ".elf"))
        r = self.run_script(self.boards, self.dist, TAG)
        self.assertEqual(r.returncode, 1)
        self.assertIn("::error::" + pub("ablabs_xiao_nrf54l15_lr2021_companion", ".elf"), r.stdout)

    def test_unknown_status_exits_1_with_an_error(self):
        doc = boards_doc()
        doc["boards"][0]["status"] = "soon"
        self.write_boards(doc)
        r = self.run_script(self.boards, self.dist, TAG)
        self.assertEqual(r.returncode, 1)
        self.assertIn("::error::", r.stdout)
        self.assertIn("unknown status", r.stdout)

    def test_missing_boards_file_exits_1(self):
        r = self.run_script(os.path.join(self.tmp.name, "missing.json"), self.dist, TAG)
        self.assertEqual(r.returncode, 1)
        self.assertIn("::error::", r.stdout)

    def test_usage(self):
        with contextlib.redirect_stdout(io.StringIO()):
            self.assertEqual(crb.main(["x"]), 2)


if __name__ == "__main__":
    unittest.main()
