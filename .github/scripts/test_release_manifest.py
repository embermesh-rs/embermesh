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
LOCK = os.path.join(HERE, "..", "otafix.lock")
GDFU_LOCK = os.path.join(HERE, "..", "gdfu.lock")

spec = importlib.util.spec_from_file_location("release_manifest", SCRIPT)
rm = importlib.util.module_from_spec(spec)
spec.loader.exec_module(rm)  # importing must not run main()

TAG = "v1.19.0.1-rc.1"
COMMIT = "a" * 40
LIBRARY = "c" * 40
KEY = "b" * 64


def dfu_zip(path, manifest=None, image="application", sd_req=182):
    if manifest is None:
        manifest = {"manifest": {image: {"init_packet_data": {"softdevice_req": [sd_req]}}}}
    with zipfile.ZipFile(path, "w") as z:
        z.writestr("manifest.json", json.dumps(manifest))


def dfu_bytes(image="application", sd_req=182):
    buf = io.BytesIO()
    with zipfile.ZipFile(buf, "w") as z:
        z.writestr("manifest.json", json.dumps(
            {"manifest": {image: {"init_packet_data": {"softdevice_req": [sd_req]}}}}))
    return buf.getvalue()


def tool_members(lock=None):
    """Member name -> bytes of a correct tools bundle."""
    lock = lock or rm.load_lock(LOCK)
    members = {}
    for name, kind, _board in rm.tool_table():
        members[name] = dfu_bytes() if kind == "wipe-dfu" else name.encode()
    for e in lock["entries"]:
        members[f"tools/{e['package']}"] = dfu_bytes("bootloader", e["sd_req"])
    for e in rm.load_lock(GDFU_LOCK, "gdfu_lock")["entries"]:
        members[f"tools/{e['package']}"] = dfu_bytes("bootloader", e["sd_req"])
    members[rm.GDFU_LICENSE] = b"MIT License"
    for name in rm.LICENSES:
        members[f"tools/{name}"] = name.encode()
    members[rm.EM_WEB] = rm.EM_WEB.encode()
    return members


def write_bundle(dist, members, tag=TAG):
    with tarfile.open(os.path.join(dist, f"embermesh-tools-{tag}.tar.gz"), "w:gz") as t:
        for name, data in members.items():
            info = tarfile.TarInfo(name)
            info.size = len(data)
            t.addfile(info, io.BytesIO(data))


def make_dist(dist, tag=TAG):
    """Every file the table names, as small stubs, and the tools bundle."""
    for name, kind, _board, _role in rm.table(tag):
        path = os.path.join(dist, name)
        if kind == "nrf-dfu":
            dfu_zip(path)
        else:
            with open(path, "wb") as f:
                f.write(name.encode())
    write_bundle(dist, tool_members(), tag)


def run(dist, tag=TAG, lock=LOCK, gdfu_lock=GDFU_LOCK, **env):
    e = {"PATH": os.environ.get("PATH", ""), "GITHUB_SHA": COMMIT, "EMBER_MESHCORE_SHA": LIBRARY,
         "EM_OTA_PUBKEY": KEY}
    e.update(env)
    return subprocess.run([sys.executable, "-I", SCRIPT, dist, tag, lock, gdfu_lock], env=e,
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
        paths = ([t[0] for t in rm.table(TAG)] + [p for p, _, _ in rm.tool_table()] + [rm.EM_WEB]
                 + [f"tools/{e['package']}" for e in rm.load_lock(LOCK)["entries"]]
                 + [f"tools/{e['package']}" for e in rm.load_lock(GDFU_LOCK, "gdfu_lock")["entries"]]
                 + [rm.GDFU_LICENSE] + [f"tools/{name}" for name in rm.LICENSES])
        self.assertEqual(len(paths), len(set(paths)))
        for p in paths:
            self.assertRegex(p, r"^(tools/)?[A-Za-z0-9._-]+$")

    def test_no_dev_or_unreleased_images(self):
        for p, *_ in rm.table(TAG):
            for bad in ("ablabs", "lr2021", "_bridge_", "_maint", "-dev", "selftest", "ui_stress",
                        "bench", "settings-probe", "ext-probe", "rx-fix-8b5"):
                self.assertNotIn(bad, p)

    def test_untested_boards_are_listed(self):
        rows = list(rm.table(TAG))
        by_board = {}
        for path, kind, board, role in rows:
            by_board.setdefault(board, set()).add((kind, role))
        nrf = {(k, r) for k in ("nrf-uf2", "nrf-dfu")
               for r in ("repeater", "companion", "room-server", "sensor", "kiss")}
        self.assertEqual(by_board["rak4631"], nrf)
        # The SenseCAP Solar Node P1 and the Heltec T114 have the five nRF52840 roles.
        self.assertEqual(by_board["seeed-sensecap-solar"], nrf)
        self.assertEqual(by_board["heltec-t114"], nrf)
        # So do the Seeed Wio Tracker L1 and the RAK WisMesh Tag.
        self.assertEqual(by_board["seeed-wio-tracker-l1"], nrf)
        self.assertEqual(by_board["rak-wismesh-tag"], nrf)
        # And the Elecrow ThinkNode M3 and M1 and the LilyGo T-Echo Lite.
        self.assertEqual(by_board["elecrow-thinknode-m3"], nrf)
        self.assertEqual(by_board["elecrow-thinknode-m1"], nrf)
        self.assertEqual(by_board["lilygo-techo-lite"], nrf)
        # The Seeed T1000-E has the repeater and companion only, as the RAK3401.
        self.assertEqual(by_board["seeed-t1000e"], by_board["rak3401-1w"])
        self.assertEqual(by_board["seeed-t1000e"],
                         {(k, r) for k in ("nrf-uf2", "nrf-dfu") for r in ("repeater", "companion")})
        self.assertEqual(by_board["rak3112"], by_board["xiao-esp32s3"])
        # The LilyGo T-Beam 1W has the RAK3112's files.
        self.assertEqual(by_board["lilygo-tbeam-1w"], by_board["rak3112"])
        self.assertEqual(by_board["station-g2"], by_board["rak3112"])
        # The Heltec WiFi LoRa 32 boards and the T-Beam Supreme have the six node roles and no
        # uplink images.
        heltec = ({("esp-merged", r) for r in ("companion", "repeater", "room-server", "sensor", "kiss", "observer")}
                  | {("esp-ota", r) for r in ("companion", "repeater", "room-server", "observer")})
        for b in ("heltec-v3", "heltec-v4", "heltec-v4r8", "lilygo-tbeam-supreme"):
            self.assertEqual(by_board[b], heltec, b)
        self.assertEqual(by_board["lilygo-tdeck"], {("esp-merged", "companion"), ("esp-ota", "companion")})
        tools = {(kind, board) for _, kind, board in rm.tool_table()}
        self.assertTrue({("maint-dfu", "rak4631"), ("wipe-dfu", "rak4631"), ("wipe-uf2", "rak4631")} <= tools)
        self.assertTrue({("maint-dfu", "seeed-t1000e"), ("wipe-dfu", "seeed-t1000e"),
                         ("wipe-uf2", "seeed-t1000e")} <= tools)
        for b in ("seeed-sensecap-solar", "heltec-t114", "seeed-wio-tracker-l1", "rak-wismesh-tag",
                  "elecrow-thinknode-m3", "elecrow-thinknode-m1", "lilygo-techo-lite"):
            self.assertTrue({("maint-dfu", b), ("wipe-dfu", b), ("wipe-uf2", b)} <= tools, b)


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
        self.assertEqual(m["version"], "1.19.0.1-rc.1", "what the images report")
        self.assertTrue(m["prerelease"])
        self.assertEqual(m["commit"], COMMIT)
        self.assertEqual(m["emberMeshcoreCommit"], LIBRARY)
        self.assertEqual(m["created"], "1970-01-01T00:00:00Z")
        self.assertEqual(m["otaKey"], KEY)
        listed = sorted(f["path"] for f in m["files"])
        lock = rm.load_lock(LOCK)
        want = sorted([t[0] for t in rm.table(TAG)] + [p for p, _, _ in rm.tool_table()] + [rm.EM_WEB]
                      + [f"tools/{e['package']}" for e in lock["entries"]]
                      + [f"tools/{e['package']}" for e in rm.load_lock(GDFU_LOCK, "gdfu_lock")["entries"]]
                      + [rm.GDFU_LICENSE] + [f"tools/{name}" for name in rm.LICENSES])
        self.assertEqual(listed, want)
        kinds = {f["kind"] for f in m["files"]}
        self.assertTrue({"maint-dfu", "wipe-dfu", "wipe-uf2", "otafix-dfu", "em-web"} <= kinds)
        for f in m["files"]:
            if f["kind"] == "wipe-dfu":
                self.assertEqual(f["dfu"], {"sdReq": [182]})
                self.assertIsNone(f["role"])
            if f["kind"] == "wipe-uf2":
                self.assertTrue(f["path"].endswith("_WIPE-identity-and-contacts.uf2"))
            if f["kind"] == "otafix-dfu":
                pin = next(e for e in lock["entries"] if f["path"] == f"tools/{e['package']}")
                self.assertEqual(f["board"], pin["board"])
                self.assertIsNone(f["role"])
                self.assertEqual(f["dfu"], {"sdReq": [pin["sd_req"]]})
                self.assertEqual(f["bootloader"], {
                    "name": "OTAFIX", "version": lock["version"], "boardId": pin["board_id"],
                    "softdevice": pin["softdevice"], "upstreamUrl": pin["url"],
                    "upstreamSha256": pin["sha256"], "replacesBoardIds": pin["replaces_board_ids"]})
            if f["kind"] == "nrf-dfu":
                self.assertEqual(f["dfu"], {"sdReq": [182]})
            if f["kind"] == "maint-dfu":
                self.assertEqual(f["maintProtocol"], rm.MAINT_PROTOCOL)
            if f["kind"] == "em-web":
                self.assertIsNone(f["board"])
                self.assertIsNone(f["role"])

    def test_a_final_tag_is_not_a_prerelease(self):
        os.remove(os.path.join(self.dist, f"embermesh-tools-{TAG}.tar.gz"))
        make_dist(self.dist, "v1.19.0.1")
        r = run(self.dist, tag="v1.19.0.1")
        self.assertEqual(r.returncode, 0, r.stderr)
        m = json.loads(r.stdout)
        self.assertEqual((m["format"], m["tag"], m["version"]), (1, "v1.19.0.1", "1.19.0.1"))
        self.assertIs(m["prerelease"], False)

    def test_the_library_commit_is_required(self):
        # A branch name is not a record of what was built.
        for bad in ("", "dev", "c" * 39, "C" * 40):
            r = run(self.dist, EMBER_MESHCORE_SHA=bad)
            self.assertNotEqual(r.returncode, 0, bad)
            self.assertIn("EMBER_MESHCORE_SHA", r.stderr)

    def test_gdfu_entries_have_their_own_kind_and_a_band(self):
        m = json.loads(run(self.dist).stdout)
        lock = rm.load_lock(GDFU_LOCK, "gdfu_lock")
        by_path = {f["path"]: f for f in m["files"]}
        for pin in lock["entries"]:
            f = by_path[f"tools/{pin['package']}"]
            self.assertEqual((f["kind"], f["board"], f["role"]), ("gdfu-dfu", pin["board"], None))
            self.assertEqual(f["dfu"], {"sdReq": [pin["sd_req"]]})
            self.assertEqual(f["bootloader"], {
                "name": "GDFU", "version": lock["version"], "boardId": pin["board_id"],
                "softdevice": pin["softdevice"], "upstreamUrl": pin["url"],
                "upstreamSha256": pin["sha256"], "replacesBoardIds": pin["replaces_board_ids"],
                "band": pin["band"]})
        # Nothing of GDFU is listed as OTAFIX, which a flasher without GDFU would offer.
        for f in m["files"]:
            if "gdfu" in f["path"]:
                self.assertIn(f["kind"], ("gdfu-dfu", "license"))
        lic = by_path[rm.GDFU_LICENSE]
        self.assertEqual((lic["kind"], lic["board"], lic["role"]), ("license", None, None))
        self.assertNotIn("bootloader", lic)

    def test_the_licences_are_listed_on_their_own_and_in_the_bundle(self):
        by_path = {f["path"]: f for f in json.loads(run(self.dist).stdout)["files"]}
        for name in ("LICENSE", "THIRD_PARTY_NOTICES.txt", "LICENSE-lua.txt"):
            for path in (name, f"tools/{name}"):
                f = by_path[path]
                self.assertEqual((f["kind"], f["board"], f["role"]), ("license", None, None))

    def test_a_missing_licence_fails(self):
        for name in ("LICENSE", "THIRD_PARTY_NOTICES.txt", "LICENSE-lua.txt"):
            members = tool_members()
            del members[f"tools/{name}"]
            write_bundle(self.dist, members)
            r = run(self.dist)
            self.assertNotEqual(r.returncode, 0, name)
            self.assertIn("must hold exactly", r.stderr)
            write_bundle(self.dist, tool_members())
            path = os.path.join(self.dist, name)
            os.rename(path, path + ".away")
            r = run(self.dist)
            self.assertNotEqual(r.returncode, 0, name)
            self.assertIn(f"release-manifest: {name}: ", r.stderr)
            os.rename(path + ".away", path)

    def test_bundle_missing_gdfu_files_fails(self):
        for part in ("update-gdfu", "gdfu-LICENSE"):
            members = tool_members()
            del members[next(n for n in members if part in n)]
            write_bundle(self.dist, members)
            r = run(self.dist)
            self.assertNotEqual(r.returncode, 0, part)
            self.assertIn("must hold exactly", r.stderr)

    def test_gdfu_package_for_another_softdevice_fails(self):
        members = tool_members()
        name = next(n for n in members if "heltec_t114_915_update-gdfu" in n)
        members[name] = dfu_bytes("bootloader", 0x0123)  # the lock pins S140 6.1.1 (0xB6)
        write_bundle(self.dist, members)
        r = run(self.dist)
        self.assertNotEqual(r.returncode, 0)
        self.assertIn("lock pins", r.stderr)

    def test_a_bad_gdfu_lock_fails(self):
        bad = os.path.join(self.dist, "bad.lock")
        with open(bad, "w", encoding="utf-8") as f:
            f.write("{}")
        r = run(self.dist, gdfu_lock=bad)
        self.assertNotEqual(r.returncode, 0)
        self.assertIn("gdfu.lock:", r.stderr)

    def test_output_is_deterministic(self):
        a = run(self.dist, SOURCE_DATE_EPOCH="1")
        b = run(self.dist, SOURCE_DATE_EPOCH="1")
        self.assertEqual(a.stdout, b.stdout)

    def test_missing_file_fails(self):
        os.remove(os.path.join(self.dist, f"xiao_esp32s3_companion-{TAG}.ota"))
        r = run(self.dist)
        self.assertNotEqual(r.returncode, 0)
        self.assertIn("release-manifest:", r.stderr)

    def test_images_are_listed_under_their_tag(self):
        files = json.loads(run(self.dist).stdout)["files"]
        for f in files:
            if not f["path"].startswith("tools/") and f["kind"] != "license":
                self.assertIn(f"-{TAG}", f["path"])

    def test_images_without_the_tag_or_of_another_fail(self):
        name = f"rak4631_companion-{TAG}.uf2"
        for other in ("rak4631_companion.uf2", "rak4631_companion-v1.19.0.1.uf2"):
            with self.subTest(other=other):
                os.rename(os.path.join(self.dist, name), os.path.join(self.dist, other))
                r = run(self.dist)
                self.assertNotEqual(r.returncode, 0)
                self.assertIn(f"release-manifest: {name}: ", r.stderr)
                os.rename(os.path.join(self.dist, other), os.path.join(self.dist, name))

    def test_unlisted_file_is_not_listed(self):
        with open(os.path.join(self.dist, "extra.bin"), "wb") as f:
            f.write(b"x")
        r = run(self.dist)
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertNotIn("extra.bin", r.stdout)

    def test_bundle_with_extra_member_fails(self):
        members = tool_members()
        members["tools/extra.bin"] = b"x"
        write_bundle(self.dist, members)
        self.assertNotEqual(run(self.dist).returncode, 0)

    def test_bundle_missing_an_otafix_package_fails(self):
        members = tool_members()
        del members[next(n for n in members if "update-otafix" in n)]
        write_bundle(self.dist, members)
        r = run(self.dist)
        self.assertNotEqual(r.returncode, 0)
        self.assertIn("must hold exactly", r.stderr)

    def test_otafix_package_for_another_softdevice_fails(self):
        members = tool_members()
        name = next(n for n in members if "heltec_t1_update-otafix" in n)
        members[name] = dfu_bytes("bootloader", 0x0123)  # the lock pins S140 6.1.1 (0xB6)
        write_bundle(self.dist, members)
        r = run(self.dist)
        self.assertNotEqual(r.returncode, 0)
        self.assertIn("lock pins", r.stderr)

    def test_otafix_package_that_is_an_application_fails(self):
        members = tool_members()
        name = next(n for n in members if "rak3401_1w_update-otafix" in n)
        members[name] = dfu_bytes("application", 0x00B6)
        write_bundle(self.dist, members)
        self.assertNotEqual(run(self.dist).returncode, 0)

    def test_a_bad_lock_fails(self):
        bad = os.path.join(self.dist, "bad.lock")
        with open(bad, "w", encoding="utf-8") as f:
            f.write("{}")
        r = run(self.dist, lock=bad)
        self.assertNotEqual(r.returncode, 0)
        self.assertIn("otafix.lock:", r.stderr)

    def test_bad_inputs_fail(self):
        self.assertNotEqual(run(self.dist, tag="v1.19.0").returncode, 0)
        self.assertNotEqual(run(self.dist, GITHUB_SHA="xyz").returncode, 0)
        self.assertNotEqual(run(self.dist, EM_OTA_PUBKEY="12").returncode, 0)


class Lock(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        with open(LOCK, encoding="utf-8") as f:
            self.good = json.load(f)

    def load(self, lock):
        path = os.path.join(self.tmp.name, "otafix.lock")
        with open(path, "w", encoding="utf-8") as f:
            json.dump(lock, f)
        return rm.load_lock(path)

    def test_the_checked_in_lock_is_valid(self):
        lock = rm.load_lock(LOCK)
        by_file = {e["file"]: e for e in lock["entries"]}
        self.assertEqual(sorted(e["board"] for e in lock["entries"]),
                         ["heltec-t1", "lilygo-techo", "rak3401-1w", "xiao-nrf52840", "xiao-nrf52840"])
        # The SoftDevice is the one the board's images are built for (xtask/src/table.rs).
        self.assertEqual(by_file["heltec_t1"]["sd_req"], 0x00B6)
        self.assertEqual(by_file["xiao_nrf52840"]["sd_req"], 0x0123)
        self.assertEqual(by_file["xiao_nrf52840_sense"]["sd_req"], 0x0123)

    def refused(self, mutate):
        lock = json.loads(json.dumps(self.good))
        mutate(lock)
        with self.assertRaises(SystemExit) as cm:
            self.load(lock)
        self.assertIn("otafix.lock:", str(cm.exception.code))

    def test_bad_locks_are_refused(self):
        self.refused(lambda l: l.update(format=2))
        self.refused(lambda l: l.update(extra=1))
        self.refused(lambda l: l.update(entries=[]))
        self.refused(lambda l: l.update(version="1 2"))
        self.refused(lambda l: l["entries"][0].update(sha256="A" * 64))
        self.refused(lambda l: l["entries"][0].update(sha256="a" * 63))
        self.refused(lambda l: l["entries"][0].update(size=1000))
        self.refused(lambda l: l["entries"][0].update(size=True))
        self.refused(lambda l: l["entries"][0].update(board="rak3112"))
        self.refused(lambda l: l["entries"][0].update(board_id="a b"))
        self.refused(lambda l: l["entries"][0].update(replaces_board_ids="x"))
        self.refused(lambda l: l["entries"][0].update(extra=1))
        # The wrong SoftDevice for the board (the XIAO is S140 7.3.0).
        self.refused(lambda l: l["entries"][0].update(softdevice="S140 6.1.1"))
        # URLs outside the upstream releases, not https, or not a UF2.
        for url in ("http://github.com/oltaco/Adafruit_nRF52_Bootloader_OTAFIX/releases/download/x/a.uf2",
                    "https://example.com/oltaco/Adafruit_nRF52_Bootloader_OTAFIX/releases/download/x/a.uf2",
                    "https://github.com/oltaco/Adafruit_nRF52_Bootloader_OTAFIX/releases/download/x/a.zip",
                    "https://github.com/oltaco/Adafruit_nRF52_Bootloader_OTAFIX/releases/download/../a.uf2",
                    "https://github.com/oltaco/Adafruit_nRF52_Bootloader_OTAFIX/releases/download/x/a b.uf2"):
            self.refused(lambda l, u=url: l["entries"][0].update(url=u))
        # Duplicates.
        self.refused(lambda l: l["entries"][1].update(file=l["entries"][0]["file"]))
        self.refused(lambda l: l["entries"][1].update(board_id=l["entries"][0]["board_id"]))

    def test_not_json_or_missing(self):
        with self.assertRaises(SystemExit):
            rm.load_lock(os.path.join(self.tmp.name, "missing"))
        path = os.path.join(self.tmp.name, "junk")
        with open(path, "w", encoding="utf-8") as f:
            f.write("not json")
        with self.assertRaises(SystemExit):
            rm.load_lock(path)


class GdfuLock(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        with open(GDFU_LOCK, encoding="utf-8") as f:
            self.good = json.load(f)

    def load(self, lock):
        path = os.path.join(self.tmp.name, "gdfu.lock")
        with open(path, "w", encoding="utf-8") as f:
            json.dump(lock, f)
        return rm.load_lock(path, "gdfu_lock")

    def test_the_checked_in_lock_has_every_board_and_band(self):
        lock = rm.load_lock(GDFU_LOCK, "gdfu_lock")
        builds = {(e["file"], e["band"]) for e in lock["entries"]}
        files = ("xiao_nrf52840", "xiao_nrf52840_sense", "rak3401_1w", "rak4631", "heltec_t114",
                 "seeed_sensecap_solar")
        self.assertEqual(builds, {(f, b) for f in files for b in ("433", "868", "915")})
        self.assertEqual(len(lock["entries"]), 18)
        self.assertIn("xiao_nrf52840_915_update-gdfu-2026.12.3-em1.zip",
                      [e["package"] for e in lock["entries"]])

    def refused(self, mutate):
        lock = json.loads(json.dumps(self.good))
        mutate(lock)
        with self.assertRaises(SystemExit) as cm:
            self.load(lock)
        self.assertIn("gdfu.lock:", str(cm.exception.code))

    def test_bad_locks_are_refused(self):
        self.refused(lambda l: l.update(format=2))
        self.refused(lambda l: l.update(extra=1))
        self.refused(lambda l: l.update(name="OTAFIX"))
        self.refused(lambda l: l.update(upstream="https://github.com/someone/gdfu-bootloader"))
        self.refused(lambda l: l.update(entries=[]))
        self.refused(lambda l: l.update(entries=l["entries"] * 2))
        for version in ("2026.12.3", "gdfu-2026.12", "gdfu-2026.12.3-dirty", "gdfu-2026.12.3-em2"):
            self.refused(lambda l, v=version: l.update(version=v))  # the last: not the URLs'
        first = lambda **kw: self.refused(lambda l: l["entries"][0].update(**kw))
        first(file="xiao_nrf52840_ble")
        first(file=["xiao_nrf52840"])
        first(board="rak4631")
        first(board_id="nRF52840-SeeedXiaoSense-v1")
        first(replaces_board_ids=["WisBlock-RAK4631-Board"])
        first(softdevice="S140 6.1.1")
        first(band="900")
        first(band=433)
        first(band="868")  # the URL is the 433 one
        first(gdfu_board=7)
        first(gdfu_board="6")
        first(sha256="A" * 64)
        first(sha256=self.good["entries"][1]["sha256"])
        first(size=1000)
        first(size=True)
        first(extra=1)
        first(url=self.good["entries"][1]["url"])
        first(url=self.good["entries"][0]["url"].replace("https://", "http://"))
        self.refused(lambda l: l["entries"][0].pop("band"))
        self.refused(lambda l: l["entries"].append(dict(l["entries"][0], sha256="0" * 64)) or l["entries"].pop(1))


if __name__ == "__main__":
    unittest.main()
