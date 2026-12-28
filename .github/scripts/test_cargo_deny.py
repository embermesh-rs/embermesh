#!/usr/bin/env python3
"""Tests for cargo_deny.py (standard library only; without cargo, cargo-deny or the network).

    python3 -I .github/scripts/test_cargo_deny.py

embermesh and ember-meshcore each have a copy of this file: change both.
"""

import contextlib
import importlib.util
import io
import subprocess
import tempfile
import unittest
from pathlib import Path
from unittest import mock

HERE = Path(__file__).resolve().parent

spec = importlib.util.spec_from_file_location("cargo_deny", HERE / "cargo_deny.py")
cargo_deny = importlib.util.module_from_spec(spec)
spec.loader.exec_module(cargo_deny)  # importing must not run main()


class PathCrates(unittest.TestCase):
    """A repository with a workspace and a firmware crate, and ember-meshcore beside it."""

    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.top = Path(tmp.name).resolve()
        for path, text in {
            "embermesh/Cargo.toml": '[workspace]\nmembers = ["app", "tools/*"]\n',
            "embermesh/tools/one/Cargo.toml": "",
            "embermesh/app/Cargo.toml": "",
            "embermesh/fw/Cargo.toml": '[package]\nname = "fw"\n[workspace]\n',
            "ember-meshcore/Cargo.toml": '[workspace]\nmembers = ["meshcore"]\n',
            "ember-meshcore/meshcore/Cargo.toml": "",
        }.items():
            (self.top / path).parent.mkdir(parents=True, exist_ok=True)
            (self.top / path).write_text(text, encoding="utf-8")
        cargo_deny.own_crates.cache_clear()
        self.addCleanup(cargo_deny.own_crates.cache_clear)

    def run_main(self, *path_crates):
        """main() over one lockfile whose tree has the vendored crate of KNOWN_BAD, a crate of
        crates.io and `path_crates`, with a cargo-deny that finds nothing. (exit code, output)"""
        crates = ["ember-meshcore/vendor/" + cargo_deny.KNOWN_BAD[0], *path_crates]
        packages = [{"name": c.rsplit("/", 1)[-1], "version": "1.0.0", "source": None,
                     "manifest_path": str(self.top / c / "Cargo.toml")} for c in crates]
        packages.append({"name": "serde", "version": "1.0.0", "source": cargo_deny.CRATES_IO,
                         "manifest_path": "/registry/serde-1.0.0/Cargo.toml"})
        out = io.StringIO()
        with (mock.patch.object(cargo_deny, "ROOT", self.top / "embermesh"),
              mock.patch.object(cargo_deny, "lockfiles", lambda: [Path("."), Path("fw")]),
              mock.patch.object(cargo_deny, "read_index", lambda crate: None),
              mock.patch.object(cargo_deny, "metadata",
                                lambda d: cargo_deny.as_crates_io({"packages": [dict(p) for p in packages]})),
              mock.patch.object(cargo_deny, "deny",
                                lambda *a, **k: subprocess.CompletedProcess(a, 0)),
              mock.patch.object(cargo_deny, "refuses_known_bad", lambda *a: True),
              contextlib.redirect_stdout(out)):
            return cargo_deny.main(), out.getvalue()

    def test_our_crates_and_the_vendored_ones_pass(self):
        code, out = self.run_main("embermesh/app", "embermesh/tools/one", "embermesh/fw",
                                  "ember-meshcore/meshcore", "embermesh/vendor/littlefs2")
        self.assertEqual((code, "::error::" in out), (0, False), out)

    def test_a_path_crate_from_elsewhere_fails(self):
        for stray in ("embermesh/third_party/lib",  # a copy that cargo makes a member by itself
                      "embermesh/app/lib", "ember-meshcore/lib", "other/lib",
                      "embermesh/third_party/vendor/lib", "other/vendor/lib"):
            with self.subTest(stray):
                code, out = self.run_main("embermesh/app", stray)
                self.assertEqual(code, 1, out)
                self.assertIn(f"::error::{self.top / stray / 'Cargo.toml'} is not checked", out)


if __name__ == "__main__":
    unittest.main()
