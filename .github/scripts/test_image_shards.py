#!/usr/bin/env python3
"""Tests for image_shards.py (standard library only).

    python3 -I .github/scripts/test_image_shards.py
"""

import contextlib
import importlib.util
import io
import json
import os
import tempfile
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))

spec = importlib.util.spec_from_file_location("image_shards", os.path.join(HERE, "image_shards.py"))
shards = importlib.util.module_from_spec(spec)
spec.loader.exec_module(shards)  # importing must not run main()

NRF52 = ("xiao-nrf52840", "heltec-t1", "new-nrf52-board")
NRF54 = ("xiao-nrf54l15", "ablabs-xiao-nrf54l15-lr2021")
ESP = ("xiao-esp32s3", "rak3112", "lilygo-tdeck", "new-esp-board")


def table():
    """A small `cargo xtask list --json` document. The `new-*` boards have no entry in SECONDS."""
    boards, images = [], []

    def board(name, chip, shipped, unshipped):
        boards.append({"name": name, "alias": name, "title": name, "chip": chip, "status": "released"})
        for role in shipped + unshipped:
            images.append({"board": name, "role": role, "bin": f"{name}_{role}".replace("-", "_"),
                           "shipped": role in shipped, "release": role in shipped})

    for name in NRF52:
        board(name, "nrf52840", ["companion", "repeater"], ["maint", "wipe", "bringup"])
    for name in NRF54:
        board(name, "nrf54l15", ["companion", "room-server"], ["p256-selftest"])
    for name in ESP:
        board(name, "esp32s3", ["companion", "observer"], ["bringup"])
    return {"format": 1, "boards": boards, "images": images}


class Shards(unittest.TestCase):
    def test_every_image_is_in_exactly_one_shard(self):
        for family, names in (("nrf", NRF52 + NRF54), ("esp", ESP)):
            want = sorted(i["bin"] for i in table()["images"]
                          if i["board"] in names and (i["shipped"] or i["role"] in ("maint", "wipe")))
            for total in range(1, len(names) + 1):
                parts = shards.shards(table(), family, total)
                self.assertEqual(len(parts), total)
                self.assertEqual(sorted(b for p in parts for b in p[2]), want)

    def test_a_board_stays_whole(self):
        parts = shards.shards(table(), "nrf", 3)
        self.assertEqual(sorted(b for p in parts for b in p[1]), sorted(NRF52 + NRF54))
        for _, boards, bins in parts:
            for board in boards:
                mine = [b for b in bins if b.startswith(board.replace("-", "_") + "_")]
                self.assertEqual(len(mine), 4 if board in NRF52 else 2)

    def test_the_debug_images_are_left_out(self):
        bins = [b for f in shards.FAMILIES for p in shards.shards(table(), f, 1) for b in p[2]]
        self.assertFalse([b for b in bins if b.endswith(("bringup", "p256_selftest"))])

    def test_the_nrf54_boards_share_a_cold_start(self):
        parts = shards.shards(table(), "nrf", 2)
        self.assertEqual(sorted(sum(b in NRF54 for b in p[1]) for p in parts), [0, 2])

    def test_an_image_it_cannot_place_is_refused(self):
        def change(key, value, where="images"):
            data = table()
            data[where][0][key] = value
            return data
        unknown_role = change("role", "new-tool")
        unknown_role["images"][0]["shipped"] = False
        twice = table()
        twice["images"].append(dict(twice["images"][0]))
        for data in (unknown_role, twice, change("board", "nowhere"), change("shipped", "yes"),
                     change("bin", "two words"), change("bin", "line\nbreak"),
                     change("chip", "nrf9160", "boards"), {**table(), "format": 2}, []):
            with self.assertRaises(shards.Refused):
                shards.shards(data, "esp", 1)

    def test_an_empty_shard_is_refused(self):
        # An empty ONLY builds every image.
        for family, total in (("esp", len(ESP) + 1), ("esp", 0), ("riscv", 1)):
            with self.assertRaises(shards.Refused):
                shards.shards(table(), family, total)


class Main(unittest.TestCase):
    def run_main(self, *args, text=None):
        with tempfile.TemporaryDirectory() as d:
            path = os.path.join(d, "boards.json")
            with open(path, "w", encoding="utf-8") as f:
                f.write(json.dumps(table()) if text is None else text)
            out, err = io.StringIO(), io.StringIO()
            with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
                code = shards.main(["image_shards.py", path, *args])
        return code, out.getvalue(), err.getvalue()

    def test_prints_the_bins_of_one_shard_on_one_line(self):
        parts = shards.shards(table(), "esp", 2)
        for index in range(2):
            code, out, err = self.run_main("esp", str(index), "2")
            self.assertEqual((code, out), (0, " ".join(parts[index][2]) + "\n"))
            self.assertIn(f"* esp {index}: ", err)

    def test_errors_print_no_bins(self):
        for args, text in ((("esp", "2", "2"), None), (("esp", "-1", "2"), None), (("esp", "x", "2"), None),
                           (("esp", "0", "99"), None), (("esp", "0"), None), (("esp", "0", "1"), "not json"),
                           (("esp", "0", "1"), '{"format": 1}')):
            code, out, err = self.run_main(*args, text=text)
            self.assertNotEqual(code, 0)
            self.assertEqual(out, "")
            self.assertIn("::error::", err)


if __name__ == "__main__":
    unittest.main()
