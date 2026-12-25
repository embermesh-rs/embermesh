#!/usr/bin/env python3
"""Tests for third_party_notices.py (standard library only; without cargo or the network).

    python3 -I .github/scripts/test_third_party_notices.py
"""

import contextlib
import importlib.util
import io
import tempfile
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent

spec = importlib.util.spec_from_file_location("third_party_notices", HERE / "third_party_notices.py")
notices = importlib.util.module_from_spec(spec)
spec.loader.exec_module(notices)  # importing must not run main()


class CrateTexts(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.top = Path(tmp.name)
        self.crate = self.top / "crate"
        self.crate.mkdir()
        (self.top / "secret").write_text("not for a release", encoding="utf-8")

    def texts(self):
        """The texts of an MIT crate in `self.crate`, and what was printed."""
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            licence, texts = notices.crate_texts({
                "name": "some-crate", "license": "MIT", "authors": ["A. Author <a@example.org>"],
                "manifest_path": str(self.crate / "Cargo.toml")})
        self.assertEqual(licence, "MIT")
        return texts, out.getvalue()

    def test_the_licence_file_of_the_crate(self):
        (self.crate / "real").write_text("its MIT text", encoding="utf-8")
        (self.crate / "LICENSE-MIT").symlink_to("real")  # a link inside the crate is fine
        self.assertEqual(self.texts(), (["its MIT text"], ""))

    def test_a_text_made_from_cargo_toml_is_a_warning(self):
        texts, out = self.texts()
        self.assertTrue(texts[0].startswith("Copyright (c) A. Author\n"), texts)
        self.assertRegex(out, r"^::warning::some-crate has no licence file")

    def test_a_link_out_of_the_crate_is_refused(self):
        for name in ("LICENSE-MIT", "NOTICE"):
            with self.subTest(name):
                link = self.crate / name
                link.symlink_to("../secret")
                with self.assertRaisesRegex(SystemExit, "is a link to a file outside"):
                    self.texts()
                link.unlink()


class Comments(unittest.TestCase):
    def test_the_notice_of_sdfat_is_read_out_of_its_quotation(self):
        source = next(texts[0] for name, _, _, _, texts in notices.EXTRAS if name == "SdFat")
        text = notices.comment(*source)
        self.assertTrue(text.startswith("Copyright (c) 2011-2018 Bill Greiman\n"), text)
        self.assertNotIn(">", text)
        self.assertIn("Permission is hereby granted", text)


if __name__ == "__main__":
    unittest.main()
