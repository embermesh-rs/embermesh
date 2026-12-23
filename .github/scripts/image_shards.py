#!/usr/bin/env python3
"""Pick the images one CI job builds, so that the jobs of build.yml together build every image.

    python3 -I .github/scripts/image_shards.py <boards.json> <nrf|esp> <index> <total>

<boards.json> is the output of `cargo xtask list --json` (format 1). Prints the bins of shard
<index> (0 to <total> - 1) on one line, for `ONLY="..." cargo xtask build all`, and all the shards
with their estimated seconds on standard error.

The images are the ones `build all` builds with no debug flag (`plan` in xtask/src/main.rs): every
shipped image, and the nRF52840 tool images (maint, wipe). Every board of the table goes to exactly
one shard, whole, because its images share most of their dependencies: a new board needs no change
here. The seconds below only balance the shards; a board without an entry gets an estimate. An
image this script cannot place (an unknown chip, or a role that is neither shipped, a tool nor a
debug image) is an error, never left out. Standard library only.
"""

import json
import re
import sys

FORMAT = 1
FAMILIES = {"nrf": ("nrf52840", "nrf54l15"), "esp": ("esp32s3",)}
TOOL_ROLES = {"maint", "wipe"}  # `Role::is_tool`; `build all` builds them for the nRF52840
DEBUG_ROLES = {"bringup", "p256-selftest"}  # `Role::is_dev`; only built with their own flag

# Seconds on an ubuntu-24.04 runner (CI run 51234879698): what the first image of a chip costs a job
# (the dependencies), then each board's images after that.
COLD = {"nrf52840": 55, "nrf54l15": 40, "esp32s3": 160}
SECONDS = {
    "xiao-nrf52840": 37,
    "heltec-t1": 42,
    "rak3401-1w": 30,
    "lilygo-techo": 40,
    "rak4631": 32,
    "heltec-t096": 26,
    "seeed-t1000e": 21,
    "seeed-sensecap-solar": 30,
    "heltec-t114": 29,
    "seeed-wio-tracker-l1": 40,
    "rak-wismesh-tag": 26,
    "elecrow-thinknode-m3": 29,
    "elecrow-thinknode-m1": 27,
    "lilygo-techo-lite": 34,
    "xiao-nrf54l15": 60,
    "ablabs-xiao-nrf54l15-lr2021": 35,
    "xiao-esp32s3": 107,
    "rak3112": 106,
    "heltec-v3": 80,
    "heltec-v4": 57,
    "heltec-v4r8": 58,
    "lilygo-tbeam-1w": 179,
    "station-g2": 147,
    "lilygo-tbeam-supreme": 95,
    "lilygo-tdeck": 77,
}
# For a board that is not in SECONDS, per image.
SECONDS_PER_IMAGE = {"nrf52840": 5, "nrf54l15": 7, "esp32s3": 13}


class Refused(Exception):
    pass


def planned(data):
    """[(board, chip, [bin, ...])] of every image `cargo xtask build all` builds, in table order."""
    if not isinstance(data, dict) or data.get("format") != FORMAT:
        raise Refused(f"not a `cargo xtask list --json` format {FORMAT} document")
    chips = {}
    for b in data["boards"]:
        if b["name"] in chips:
            raise Refused(f"board {b['name']} is listed twice")
        if not any(b["chip"] in family for family in FAMILIES.values()):
            raise Refused(f"board {b['name']} has an unknown chip {b['chip']!r}")
        chips[b["name"]] = b["chip"]
    bins, seen = {}, set()
    for i in data["images"]:
        board, role, name = i["board"], i["role"], i["bin"]
        if board not in chips:
            raise Refused(f"image {name} names an unknown board {board!r}")
        if not isinstance(i["shipped"], bool):
            raise Refused(f"image {name}: `shipped` is not a bool")
        if not i["shipped"]:
            if role in DEBUG_ROLES or (role in TOOL_ROLES and chips[board] != "nrf52840"):
                continue
            if role not in TOOL_ROLES:
                raise Refused(f"image {name} is not shipped and has an unknown role {role!r}: "
                              "does `build all` build it? (`plan` in xtask/src/main.rs)")
        # The names go to ONLY, separated by spaces.
        if not re.fullmatch(r"[A-Za-z0-9_-]+", name):
            raise Refused(f"{name!r} is not a bin name")
        if name in seen:
            raise Refused(f"image {name} is listed twice")
        seen.add(name)
        bins.setdefault(board, []).append(name)
    return [(board, chips[board], names) for board, names in bins.items()]


def shards(data, family, total):
    """[(seconds, [board, ...], [bin, ...])] for the <total> shards of a chip family."""
    if family not in FAMILIES:
        raise Refused(f"unknown family {family!r} (one of: {', '.join(FAMILIES)})")
    if total < 1:
        raise Refused(f"{total} shards")
    boards = [(SECONDS.get(board, SECONDS_PER_IMAGE[chip] * len(names)), board, chip, names)
              for board, chip, names in planned(data) if chip in FAMILIES[family]]
    out = [{"seconds": 0, "chips": set(), "boards": [], "bins": []} for _ in range(total)]
    # The longest board first, each to the shard that is done first with it. Building for a chip
    # the shard does not have yet costs the cold start, so the nRF54L15 boards stay together.
    for seconds, board, chip, names in sorted(boards, key=lambda b: (-b[0], b[1])):
        def done(s):
            return s["seconds"] + seconds + (0 if chip in s["chips"] else COLD[chip])
        best = min(out, key=done)
        best["seconds"] = done(best)
        best["chips"].add(chip)
        best["boards"].append(board)
        best["bins"] += names
    # An empty ONLY would build every image.
    if not all(s["bins"] for s in out):
        raise Refused(f"{total} {family} shards for {len(boards)} boards: a shard is empty")
    return [(s["seconds"], s["boards"], s["bins"]) for s in out]


def main(argv):
    if len(argv) != 5:
        print("::error::usage: image_shards.py <boards.json> <nrf|esp> <index> <total>", file=sys.stderr)
        return 2
    try:
        index, total = int(argv[3]), int(argv[4])
        with open(argv[1], encoding="utf-8") as f:
            parts = shards(json.load(f), argv[2], total)
        if not 0 <= index < total:
            raise Refused(f"no shard {index} of {total}")
    except (Refused, OSError, ValueError, KeyError, TypeError) as e:
        print(f"::error::image_shards: {type(e).__name__}: {e}", file=sys.stderr)
        return 1
    for n, (seconds, boards, bins) in enumerate(parts):
        mark = "*" if n == index else " "
        print(f"{mark} {argv[2]} {n}: about {seconds} s, {len(bins)} bins: {' '.join(boards)}", file=sys.stderr)
    print(" ".join(parts[index][2]))
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
