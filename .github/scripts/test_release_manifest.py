#!/usr/bin/env python3
"""Tests for release-manifest.py (standard library only).

    python3 -I .github/scripts/test_release_manifest.py
"""

import importlib.util
import io
import json
import os
import subprocess
import sys
import tarfile
import tempfile
import unittest
import zipfile

HERE = os.path.dirname(os.path.abspath(__file__))
SCRIPT = os.path.join(HERE, "release-manifest.py")

spec = importlib.util.spec_from_file_location("release_manifest", SCRIPT)
rm = importlib.util.module_from_spec(spec)
spec.loader.exec_module(rm)  # importing must not run main()

TAG = "v1.19.0.1-rc.1"
COMMIT = "a" * 40
KEY = "b" * 64


def dfu_zip(path, manifest=None):
    if manifest is None:
        manifest = {"manifest": {"application": {"init_packet_data": {"softdevice_req": [182]}}}}
    with zipfile.ZipFile(path, "w") as z:
        z.writestr("manifest.json", json.dumps(manifest))


def make_dist(dist, tag=TAG):
    """Every file the table names, as small stubs, and the tools bundle."""
    for name, kind, _board, _role in rm.table():
        path = os.path.join(dist, name)
        if kind == "nrf-dfu":
            dfu_zip(path)
        else:
            with open(path, "wb") as f:
                f.write(name.encode())
    with tarfile.open(os.path.join(dist, f"embermesh-tools-{tag}.tar.gz"), "w:gz") as t:
        for name in [n for n, _ in rm.maint_table()] + [rm.EM_WEB]:
            data = name.encode()
            info = tarfile.TarInfo(name)
            info.size = len(data)
            t.addfile(info, io.BytesIO(data))


def run(dist, tag=TAG, **env):
    e = {"PATH": os.environ.get("PATH", ""), "GITHUB_SHA": COMMIT, "EM_OTA_PUBKEY": KEY}
    e.update(env)
    return subprocess.run([sys.executable, "-I", SCRIPT, dist, tag], env=e,
                          capture_output=True, text=True, check=False)


class SdReq(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.path = os.path.join(self.tmp.name, "x.zip")

    def test_reads_ids(self):
        dfu_zip(self.path)
        self.assertEqual(rm.sd_req(self.path), [182])

    def test_malformed_manifests_die_cleanly(self):
        # A KeyError, a TypeError (a list where an object is expected), a bad value and no zip.
        for bad in ({}, [], {"manifest": []}, {"manifest": {"application": None}},
                    {"manifest": {"application": {"init_packet_data": {"softdevice_req": []}}}},
                    {"manifest": {"application": {"init_packet_data": {"softdevice_req": [True]}}}},
                    {"manifest": {"application": {"init_packet_data": {"softdevice_req": [70000]}}}}):
            dfu_zip(self.path, bad)
            with self.assertRaises(SystemExit, msg=repr(bad)) as cm:
                rm.sd_req(self.path)
            self.assertIn("release-manifest:", str(cm.exception.code))
        with open(self.path, "wb") as f:
            f.write(b"not a zip")
        with self.assertRaises(SystemExit):
            rm.sd_req(self.path)


class Entry(unittest.TestCase):
    def test_fields_and_hash(self):
        e = rm.entry("a.bin", b"abc", "esp-merged", "b", "r")
        self.assertEqual(e["size"], 3)
        self.assertEqual(e["sha256"], "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad")

    def test_empty_refused(self):
        with self.assertRaises(SystemExit):
            rm.entry("a.bin", b"", "k", None, None)


class Table(unittest.TestCase):
    def test_paths_unique_and_valid(self):
        paths = [t[0] for t in rm.table()] + [p for p, _ in rm.maint_table()] + [rm.EM_WEB]
        self.assertEqual(len(paths), len(set(paths)))
        for p in paths:
            self.assertRegex(p, r"^(tools/)?[A-Za-z0-9._-]+$")

    def test_no_dev_or_unreleased_images(self):
        for p, *_ in rm.table():
            for bad in ("rak3112", "_bridge_", "_maint", "-dev", "selftest"):
                self.assertNotIn(bad, p)


class Main(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.dist = self.tmp.name
        make_dist(self.dist)

    def test_manifest_lists_every_table_file(self):
        r = run(self.dist, SOURCE_DATE_EPOCH="0")
        self.assertEqual(r.returncode, 0, r.stderr)
        m = json.loads(r.stdout)
        self.assertEqual(m["format"], 1)
        self.assertEqual(m["tag"], TAG)
        self.assertEqual(m["version"], "1.19.0.1")
        self.assertTrue(m["prerelease"])
        self.assertEqual(m["commit"], COMMIT)
        self.assertEqual(m["created"], "1970-01-01T00:00:00Z")
        self.assertEqual(m["otaKey"], KEY)
        listed = sorted(f["path"] for f in m["files"])
        want = sorted([t[0] for t in rm.table()] + [p for p, _ in rm.maint_table()] + [rm.EM_WEB])
        self.assertEqual(listed, want)
        for f in m["files"]:
            if f["kind"] == "nrf-dfu":
                self.assertEqual(f["dfu"], {"sdReq": [182]})
            if f["kind"] == "maint-dfu":
                self.assertEqual(f["maintProtocol"], rm.MAINT_PROTOCOL)
            if f["kind"] == "em-web":
                self.assertIsNone(f["board"])
                self.assertIsNone(f["role"])

    def test_output_is_deterministic(self):
        a = run(self.dist, SOURCE_DATE_EPOCH="1")
        b = run(self.dist, SOURCE_DATE_EPOCH="1")
        self.assertEqual(a.stdout, b.stdout)

    def test_missing_file_fails(self):
        os.remove(os.path.join(self.dist, "xiao_esp32s3_companion.ota"))
        r = run(self.dist)
        self.assertNotEqual(r.returncode, 0)
        self.assertIn("release-manifest:", r.stderr)

    def test_unlisted_file_is_not_listed(self):
        with open(os.path.join(self.dist, "extra.bin"), "wb") as f:
            f.write(b"x")
        r = run(self.dist)
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertNotIn("extra.bin", r.stdout)

    def test_bundle_with_extra_member_fails(self):
        with tarfile.open(os.path.join(self.dist, f"embermesh-tools-{TAG}.tar.gz"), "w:gz") as t:
            for name in [n for n, _ in rm.maint_table()] + [rm.EM_WEB, "tools/extra.bin"]:
                info = tarfile.TarInfo(name)
                info.size = 1
                t.addfile(info, io.BytesIO(b"x"))
        self.assertNotEqual(run(self.dist).returncode, 0)

    def test_bad_inputs_fail(self):
        self.assertNotEqual(run(self.dist, tag="v1.19.0").returncode, 0)
        self.assertNotEqual(run(self.dist, GITHUB_SHA="xyz").returncode, 0)
        self.assertNotEqual(run(self.dist, EM_OTA_PUBKEY="12").returncode, 0)


if __name__ == "__main__":
    unittest.main()
