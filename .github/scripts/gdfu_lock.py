#!/usr/bin/env python3
"""Read and check .github/gdfu.lock, the pinned GDFU bootloader updaters.

    python3 -I .github/scripts/gdfu_lock.py <gdfu.lock>            # one tab-separated line per entry
    python3 -I .github/scripts/gdfu_lock.py --names <gdfu.lock>    # the package names, one per line

The lock is JSON (format 1): the upstream repository, one bootloader `version` (the string
INFO_UF2.TXT shows, gdfu-Y.M.K[-rcN][-emN]) and a list of `entries`, one per updater file, that
is, per board build and radio band:

  file                the file-name prefix of the build (xiao_nrf52840, heltec_t114, ...); the
                      package is tools/<file>_<band>_update-<version>.zip
  board               the EmberMesh board name
  board_id            the exact Board-ID INFO_UF2.TXT shows once GDFU is installed
  replaces_board_ids  Board-IDs of the bootloaders it replaces that differ from its own
  softdevice          the SoftDevice the build is for; the one the board's images are built for
  band                the radio band of the build: 433, 868 or 915
  gdfu_board          the board number in the radio marker GDFU-RF:b<n>:p<profile>
  url, sha256, size   the upstream update-*_nosd.uf2 asset

A wrong value can leave a board that does not boot, so the checker is strict: each entry must be
one of the rows of BUILDS below, with exactly that row's values and the URL those give. Anything
else is an error (exit 1, message on stderr). Standard library only. The files this names are
untrusted data until gdfu.sh has checked their sha256.
"""

import importlib.util
import json
import os
import re
import sys

# The checks shared with the OTAFIX lock (next to this script).
_spec = importlib.util.spec_from_file_location(
    "otafix_lock", os.path.join(os.path.dirname(os.path.abspath(__file__)), "otafix_lock.py"))
base = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(base)
LockError = base.LockError

UPSTREAM = "https://github.com/embermesh-rs/gdfu-bootloader"
BANDS = ("433", "868", "915")
VERSION = re.compile(r"gdfu-([0-9]{1,9}\.[0-9]{1,9}\.[0-9]{1,9}(-rc[0-9]{1,9})?(-em[0-9]{1,9})?)")

# file -> (board, upstream board, Board-ID, replaced Board-IDs, SoftDevice, GDFU board number).
# The SoftDevice is the one of EmberMesh's images of the board (S140 6.1.1: app base 0x26000,
# S140 7.3.0: 0x27000); the Board-ID and number are the ones in GDFU's src/boards.
BUILDS = {
    "xiao_nrf52840": ("xiao-nrf52840", "xiao_nrf52840_ble", "nRF52840-SeeedXiao-v1", [], "S140 7.3.0", 6),
    "xiao_nrf52840_sense": ("xiao-nrf52840", "xiao_nrf52840_ble_sense", "nRF52840-SeeedXiaoSense-v1",
                            ["Seeed_XIAO_nRF52840_Sense"], "S140 7.3.0", 7),
    "rak3401_1w": ("rak3401-1w", "wiscore_rak3401", "WisBlock-RAK3401-Board",
                   ["WisBlock-RAK4631-Board"], "S140 6.1.1", 4),
    "rak4631": ("rak4631", "wiscore_rak4631_board", "WisBlock-RAK4631-Board", [], "S140 6.1.1", 5),
    "heltec_t114": ("heltec-t114", "heltec_t114", "HT-n5262", [], "S140 6.1.1", 1),
    "seeed_sensecap_solar": ("seeed-sensecap-solar", "sensecap_solar_p1",
                             "nRF52840-SeeedSenseCAPSolarP1-v1", [], "S140 7.3.0", 3),
}


def load(path):
    """Return the checked lock as {"name", "upstream", "version", "entries": [dict, ...]}."""
    need = base._need
    try:
        with open(path, "rb") as f:
            raw = json.loads(f.read(1 << 20))
    except (OSError, ValueError) as e:
        raise LockError(f"{path}: {e}") from e
    need(isinstance(raw, dict) and raw.get("format") == 1, "format must be 1")
    need(set(raw) == {"format", "name", "upstream", "version", "entries"}, "unexpected top-level keys")
    need(raw["name"] == "GDFU", "name must be GDFU")
    need(raw["upstream"] == UPSTREAM, f"upstream must be {UPSTREAM}")
    version = base._str(raw, "version", VERSION)
    release = version[len("gdfu-"):]
    entries = raw["entries"]
    need(isinstance(entries, list) and 1 <= len(entries) <= len(BUILDS) * len(BANDS),
         "entries must be a list of 1 to one per build and band")
    seen, hashes, out = set(), set(), []
    keys = {"file", "board", "board_id", "replaces_board_ids", "softdevice", "band", "gdfu_board",
            "url", "sha256", "size"}
    for e in entries:
        need(isinstance(e, dict), "an entry is not an object")
        need(set(e) == keys, f"entry keys must be exactly {sorted(keys)}")
        file = e["file"]
        need(isinstance(file, str) and file in BUILDS, f"unknown build {file!r}")
        board, src, board_id, replaces, sd, gdfu_board = BUILDS[file]
        band = e["band"]
        need(band in BANDS, f"{file}: band {band!r} is not one of {BANDS}")
        name = f"{file} {band}"
        for key, want in (("board", board), ("board_id", board_id), ("replaces_board_ids", replaces),
                          ("softdevice", sd), ("gdfu_board", gdfu_board)):
            need(type(e[key]) is type(want) and e[key] == want, f"{name}: {key} must be {want!r}, is {e[key]!r}")
        url = f"{UPSTREAM}/releases/download/v{release}/update-{src}_repeater-{release}_{band}_nosd.uf2"
        need(e["url"] == url, f"{name}: url must be {url}")
        sha = base._str(e, "sha256", base.SHA)
        size = e["size"]
        need(type(size) is int and 0 < size <= base.MAX_SIZE and size % 512 == 0,
             f"{name}: size must be whole UF2 blocks")
        need((file, band) not in seen, f"{name}: duplicate build and band")
        seen.add((file, band))
        need(sha not in hashes, f"{name}: the sha256 of another entry")
        hashes.add(sha)
        out.append(dict(e, sd_req=base.SOFTDEVICE_FWID[sd], package=f"{file}_{band}_update-{version}.zip"))
    return {"name": raw["name"], "upstream": UPSTREAM, "version": version, "entries": out}


def main(argv):
    names = argv[:1] == ["--names"]
    args = argv[1:] if names else argv
    if len(args) != 1:
        sys.exit("usage: gdfu_lock.py [--names] <gdfu.lock>")
    try:
        lock = load(args[0])
    except LockError as e:
        sys.exit(f"gdfu.lock: {e}")
    for e in lock["entries"]:
        if names:
            print(e["package"])
        else:
            print("\t".join([e["file"], e["board"], e["board_id"], e["softdevice"], e["band"],
                             str(e["gdfu_board"]), lock["version"], e["url"], e["sha256"],
                             str(e["size"]), e["package"]]))


if __name__ == "__main__":
    main(sys.argv[1:])
