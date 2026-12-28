#!/usr/bin/env python3
"""Check that a release publishes only images of boards that may be released.

    python3 -I .github/scripts/check-release-boards.py <boards.json> <dist dir> <tag>

<boards.json> is the output of `cargo xtask list --json` (format 1). Every file in <dist dir>, and
every file SHA256SUMS names, must be either
  - SHA256SUMS, LICENSE, THIRD_PARTY_NOTICES.txt, LICENSE-lua.txt,
    embermesh-nrf54-tools-<tag>.tar.gz or embermesh-tools-<tag>.tar.gz, or
  - an image file: <stem>-<tag><suffix>, with this release's <tag> and the suffix
    collect-assets.sh publishes for that board's chip (nRF52840: .uf2, -ota.zip; nRF54L15: .hex,
    .elf; ESP32-S3: -merged.bin, .ota), where the stem is the `bin` of an image with
    `release: true` whose board's status is `released` or `untested`.
The bridge repeaters (`repeater-bridge-*` roles) are refused too: collect-assets.sh does not
publish them yet, whatever the table says. A board status this script does not know, a malformed
boards.json, an image without the tag or with another one, a subdirectory in dist or any other file
is an error: a `::error::` line per problem and exit status 1. Standard library only; reads names,
never the files' contents.
"""

import json
import os
import re
import sys

FORMAT = 1
RELEASABLE = {"released", "untested"}
KNOWN_STATUS = RELEASABLE | {"unreleased"}
# The suffixes collect-assets.sh publishes, per chip, longest first where one ends another.
SUFFIXES = {
    "nrf52840": ("-ota.zip", ".uf2"),
    "nrf54l15": (".hex", ".elf"),
    "esp32s3": ("-merged.bin", ".ota"),
}


class Refused(Exception):
    pass


def load_boards(path):
    """{bin: (image, board)} of the releasable images, or raise Refused."""
    try:
        with open(path, encoding="utf-8") as f:
            data = json.load(f)
    except (OSError, ValueError) as e:
        raise Refused(f"{path}: not readable as JSON ({e})") from None
    if not isinstance(data, dict) or data.get("format") != FORMAT:
        raise Refused(f"{path}: not a `cargo xtask list --json` format {FORMAT} document")
    boards, images = data.get("boards"), data.get("images")
    if not isinstance(boards, list) or not isinstance(images, list):
        raise Refused(f"{path}: `boards` and `images` must be lists")
    by_name = {}
    for b in boards:
        if not isinstance(b, dict) or not all(isinstance(b.get(k), str) for k in ("name", "chip", "status")):
            raise Refused(f"{path}: a board without a string name, chip and status: {b!r}")
        if b["status"] not in KNOWN_STATUS:
            raise Refused(f"{path}: board {b['name']} has an unknown status {b['status']!r}")
        if b["chip"] not in SUFFIXES:
            raise Refused(f"{path}: board {b['name']} has an unknown chip {b['chip']!r}")
        if b["name"] in by_name:
            raise Refused(f"{path}: board {b['name']} is listed twice")
        by_name[b["name"]] = b
    releasable = {}
    for i in images:
        if (not isinstance(i, dict) or not all(isinstance(i.get(k), str) for k in ("board", "role", "bin"))
                or not isinstance(i.get("release"), bool)):
            raise Refused(f"{path}: an image without a string board, role and bin and a bool release: {i!r}")
        board = by_name.get(i["board"])
        if board is None:
            raise Refused(f"{path}: image {i['bin']} names an unknown board {i['board']!r}")
        # TODO (the one for the bridges, see docs/building.md): lift this with collect-assets.sh once the bridges are collected.
        if i["release"] and board["status"] in RELEASABLE and not i["role"].startswith("repeater-bridge-"):
            releasable[i["bin"]] = (i, board)
    return releasable


def check_name(name, releasable, tag):
    """None if `name` may be published, else the reason it may not."""
    if name in ("SHA256SUMS", "LICENSE", "THIRD_PARTY_NOTICES.txt", "LICENSE-lua.txt",
                f"embermesh-nrf54-tools-{tag}.tar.gz", f"embermesh-tools-{tag}.tar.gz"):
        return None
    for chip_suffixes in SUFFIXES.values():
        for suffix in chip_suffixes:
            if not name.endswith(suffix):
                continue
            stem = name[: -len(suffix)]
            if not stem.endswith(f"-{tag}"):
                if re.sub(r"-v[0-9].*$", "", stem) in releasable:
                    return (f"{name}: an image of this release carries its tag, {tag}, "
                            f"before {suffix}")
                continue
            hit = releasable.get(stem[: -len(tag) - 1])
            if hit is None:
                continue
            if suffix in SUFFIXES[hit[1]["chip"]]:
                return None
            return f"{name}: {suffix} is not a file the release publishes for a {hit[1]['chip']} board"
    return (f"{name}: not the image of a released or untested board's released role, nor a bundle "
            "or SHA256SUMS (the unreleased boards, the bridge repeaters, tool and debug images are not "
            "published on their own)")


def check(boards_path, dist, tag):
    """The list of problems (empty: the release may be published)."""
    releasable = load_boards(boards_path)
    problems = []
    names = []
    for entry in sorted(os.listdir(dist)):
        if os.path.isdir(os.path.join(dist, entry)) and not os.path.islink(os.path.join(dist, entry)):
            problems.append(f"{entry}/: a directory in {dist}; the release publishes files only")
        else:
            names.append(entry)
    sums = os.path.join(dist, "SHA256SUMS")
    if "SHA256SUMS" not in names:
        problems.append(f"no SHA256SUMS in {dist}")
    else:
        with open(sums, encoding="utf-8") as f:
            for n, line in enumerate(f, 1):
                parts = line.rstrip("\n").split(None, 1)
                if len(parts) != 2:
                    problems.append(f"SHA256SUMS line {n} is not `<sha256>  <file>`")
                    continue
                listed = parts[1].lstrip("*")
                if "/" in listed or listed not in names:
                    problems.append(f"SHA256SUMS names {listed}, which is not a file in {dist}")
                why = check_name(os.path.basename(listed), releasable, tag)
                if why:
                    problems.append(f"in SHA256SUMS: {why}")
    for name in names:
        why = check_name(name, releasable, tag)
        if why:
            problems.append(why)
    return problems


def main(argv):
    if len(argv) != 4:
        print("::error::usage: check-release-boards.py <boards.json> <dist dir> <tag>")
        return 2
    boards_path, dist, tag = argv[1:]
    try:
        problems = check(boards_path, dist, tag)
    except (Refused, OSError, UnicodeDecodeError) as e:
        problems = [str(e)]
    for p in problems:
        print(f"::error::{p}")
    if problems:
        return 1
    print(f"check-release-boards: every file in {dist} may be published")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
