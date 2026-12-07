#!/usr/bin/env python3
"""Read and check .github/otafix.lock, the pinned OTAFIX bootloader updaters.

    python3 -I .github/scripts/otafix_lock.py <otafix.lock>            # one tab-separated line per entry
    python3 -I .github/scripts/otafix_lock.py --names <otafix.lock>    # the package names, one per line

The lock is JSON (format 1): the upstream repository, one bootloader `version` (the string
INFO_UF2.TXT shows) and a list of `entries`, one per updater file:

  file                the file-name prefix of the package (xiao_nrf52840, heltec_t1, ...); the package is
                      tools/<file>_update-otafix-<version>.zip
  board               the EmberMesh board name (xiao-nrf52840, heltec-t1, rak3401-1w, lilygo-techo)
  board_id            the exact Board-ID INFO_UF2.TXT shows once the update is installed
  replaces_board_ids  Board-IDs the bootloader it replaces is known to show (seen on bench backups);
                      the same hardware, so an update from them is meant
  softdevice          the SoftDevice the build is for; it must be the one the board's EmberMesh images
                      are built for (S140 6.1.1: app base 0x26000; S140 7.3.0: 0x27000)
  url, sha256, size   the upstream update-*_nosd.uf2 asset: an https URL under `upstream`, its sha256
                      and its size in bytes

Every field is checked; anything unexpected is an error (exit 1, message on stderr). Standard library
only. The files this names are untrusted data until otafix.sh has checked their sha256.
"""

import json
import re
import sys

# Board -> SoftDevice of EmberMesh's images (xtask/src/table.rs: Board::sd_fwid and the app bases).
BOARD_SOFTDEVICE = {
    "xiao-nrf52840": "S140 7.3.0",
    "heltec-t1": "S140 6.1.1",
    "rak3401-1w": "S140 6.1.1",
    "lilygo-techo": "S140 6.1.1",
}
# SoftDevice -> firmware id the legacy DFU package requires (sd_req).
SOFTDEVICE_FWID = {"S140 6.1.1": 0x00B6, "S140 7.3.0": 0x0123}

NAME = re.compile(r"[A-Za-z0-9._-]{1,64}")
FILE = re.compile(r"[a-z0-9_]{1,40}")
SHA = re.compile(r"[0-9a-f]{64}")
MAX_SIZE = 1024 * 1024


class LockError(Exception):
    """The lock is not valid."""


def _need(cond, msg):
    if not cond:
        raise LockError(msg)


def _str(d, key, pat):
    v = d.get(key)
    _need(isinstance(v, str) and pat.fullmatch(v), f"{key}: {v!r} is not valid")
    return v


def load(path):
    """Return the checked lock as {"name", "upstream", "version", "entries": [dict, ...]}."""
    try:
        with open(path, "rb") as f:
            raw = json.loads(f.read(1 << 20))
    except (OSError, ValueError) as e:
        raise LockError(f"{path}: {e}") from e
    _need(isinstance(raw, dict) and raw.get("format") == 1, "format must be 1")
    _need(set(raw) == {"format", "name", "upstream", "version", "entries"}, "unexpected top-level keys")
    _need(raw["name"] == "OTAFIX", "name must be OTAFIX")
    upstream = raw["upstream"]
    _need(isinstance(upstream, str) and re.fullmatch(r"https://github\.com/[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+", upstream),
          "upstream must be a https://github.com/<owner>/<repo> URL")
    version = _str(raw, "version", NAME)
    entries = raw["entries"]
    _need(isinstance(entries, list) and 1 <= len(entries) <= 16, "entries must be a list of 1 to 16")
    seen_files, seen_ids = set(), set()
    out = []
    for e in entries:
        _need(isinstance(e, dict), "an entry is not an object")
        keys = {"file", "board", "board_id", "replaces_board_ids", "softdevice", "url", "sha256", "size"}
        _need(set(e) == keys, f"entry keys must be exactly {sorted(keys)}")
        file = _str(e, "file", FILE)
        board = e["board"]
        _need(board in BOARD_SOFTDEVICE, f"{file}: unknown board {board!r}")
        board_id = _str(e, "board_id", NAME)
        replaces = e["replaces_board_ids"]
        _need(isinstance(replaces, list) and len(replaces) <= 8 and all(isinstance(r, str) and NAME.fullmatch(r) for r in replaces)
              and len(set(replaces)) == len(replaces), f"{file}: replaces_board_ids is not a list of Board-IDs")
        sd = e["softdevice"]
        _need(sd == BOARD_SOFTDEVICE[board],
              f"{file}: SoftDevice {sd!r} is not the one {board} images are built for ({BOARD_SOFTDEVICE[board]})")
        url = e["url"]
        _need(isinstance(url, str) and url.startswith(upstream + "/releases/download/")
              and re.fullmatch(r"[A-Za-z0-9._/:+-]+", url) and ".." not in url, f"{file}: url is not an upstream release asset")
        _need(url.endswith(".uf2"), f"{file}: url is not a .uf2")
        sha = _str(e, "sha256", SHA)
        size = e["size"]
        _need(type(size) is int and 0 < size <= MAX_SIZE and size % 512 == 0, f"{file}: size must be whole UF2 blocks")
        _need(file not in seen_files, f"{file}: duplicate file prefix")
        seen_files.add(file)
        _need((board, board_id) not in seen_ids, f"{file}: duplicate board and Board-ID")
        seen_ids.add((board, board_id))
        out.append({"file": file, "board": board, "board_id": board_id, "replaces_board_ids": replaces,
                    "softdevice": sd, "sd_req": SOFTDEVICE_FWID[sd], "url": url, "sha256": sha, "size": size,
                    "package": f"{file}_update-otafix-{version}.zip"})
    return {"name": raw["name"], "upstream": upstream, "version": version, "entries": out}


def main(argv):
    names = argv[:1] == ["--names"]
    args = argv[1:] if names else argv
    if len(args) != 1:
        sys.exit("usage: otafix_lock.py [--names] <otafix.lock>")
    try:
        lock = load(args[0])
    except LockError as e:
        sys.exit(f"otafix.lock: {e}")
    for e in lock["entries"]:
        if names:
            print(e["package"])
        else:
            print("\t".join([e["file"], e["board"], e["board_id"], e["softdevice"], lock["version"],
                             e["url"], e["sha256"], str(e["size"]), e["package"]]))


if __name__ == "__main__":
    main(sys.argv[1:])
