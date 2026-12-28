#!/usr/bin/env python3
"""Plan the jobs of a test build (.github/workflows/test-build.yml).

    python3 -I .github/scripts/plan-test-build.py <boards.json> <boards> <roles>

<boards.json> is the output of `cargo xtask list --json` (format 1) of the commit to build. <boards>
are board names or aliases, or `all`; <roles> are role names, or empty for every role. Both are
separated by spaces or commas. Prints the build matrix as JSON on one line, one entry per board:
[{"board": ..., "chip": ..., "family": "nrf" or "esp", "bins": "<bin> <bin>"}].

Only images that the table releases (`release: true`) of boards that are `released` or `untested`
are built: never an unreleased board, a tool or a debug image. A board without one of the roles
asked for is built without it, and says so. A named board left with no image is an error; with
`all`, it is left out. Standard library only.
"""

import json
import re
import sys

FORMAT = 1
FAMILY = {"nrf52840": "nrf", "nrf54l15": "nrf", "esp32s3": "esp"}
BUILDABLE = {"released", "untested"}


class Refused(Exception):
    pass


def words(text):
    return list(dict.fromkeys(w for w in re.split(r"[\s,]+", text.lower()) if w))


def load(data):
    """(boards in table order, {board name: {role: bin}} of the images a test build may hold)."""
    if not isinstance(data, dict) or data.get("format") != FORMAT:
        raise Refused(f"not a `cargo xtask list --json` format {FORMAT} document")
    boards = data["boards"]
    images = {b["name"]: {} for b in boards}
    for i in data["images"]:
        if i["release"] is True:
            # The bins go to ONLY, separated by spaces, and into file names.
            if not re.fullmatch(r"[A-Za-z0-9_]+", i["bin"]):
                raise Refused(f"{i['bin']!r} is not a bin name")
            images[i["board"]][i["role"]] = i["bin"]
    for b in boards:
        if not re.fullmatch(r"[a-z0-9-]+", b["name"]):
            raise Refused(f"{b['name']!r} is not a board name")
        if b["chip"] not in FAMILY:
            raise Refused(f"board {b['name']} has an unknown chip {b['chip']!r}")
    return boards, images


def plan(data, board_words, role_words):
    """(matrix, notes about what was left out)."""
    boards, images = load(data)
    buildable = [b for b in boards if b["status"] in BUILDABLE and images[b["name"]]]
    valid = "valid boards: all, " + ", ".join(
        b["name"] if b["alias"] == b["name"] else f"{b['name']} ({b['alias']})" for b in buildable)
    names = {}
    for b in boards:
        names[b["name"]] = names[b["alias"]] = b

    asked = words(board_words)
    if not asked:
        raise Refused(f"no board given; {valid}")
    unknown = [w for w in asked if w != "all" and w not in names]
    if unknown:
        raise Refused(f"unknown board {', '.join(unknown)}; {valid}")
    named = [names[w] for w in asked if w != "all"]
    refused = [b["name"] for b in named if b not in buildable]
    if refused:
        raise Refused(f"{', '.join(refused)} is not released, so no build of it is handed out; {valid}")
    everything = "all" in asked
    chosen = buildable if everything else [b for b in buildable if b in named]

    roles = [w.replace("_", "-") for w in words(role_words)]
    notes = []
    if everything:
        notes += [f"{b['name']} is left out: not released" for b in boards if b not in buildable]
    have = list(dict.fromkeys(r for b in chosen for r in images[b["name"]]))
    wrong = [r for r in roles if r not in have]
    if wrong:
        raise Refused(f"no chosen board has a role {', '.join(wrong)} to hand out (tool and debug "
                      f"images never are); valid roles for these boards: {', '.join(have)}")

    matrix = []
    for b in chosen:
        mine = images[b["name"]]
        missing = [r for r in roles if r not in mine]
        bins = [mine[r] for r in roles if r in mine] if roles else list(mine.values())
        if not bins:
            why = f"{b['name']} has no {', '.join(missing)} image (it has: {', '.join(mine)})"
            if not everything:
                raise Refused(why)
            notes.append(f"{why}: left out")
            continue
        if missing:
            notes.append(f"{b['name']} has no {', '.join(missing)} image: skipped for this board")
        matrix.append({"board": b["name"], "chip": b["chip"], "family": FAMILY[b["chip"]],
                       "bins": " ".join(bins)})
    return matrix, notes


def main(argv):
    if len(argv) != 4:
        print("::error::usage: plan-test-build.py <boards.json> <boards> <roles>", file=sys.stderr)
        return 2
    try:
        with open(argv[1], encoding="utf-8") as f:
            matrix, notes = plan(json.load(f), argv[2], argv[3])
    except Refused as e:
        print(f"::error::{e}", file=sys.stderr)
        return 1
    except (OSError, ValueError, KeyError, TypeError) as e:
        print(f"::error::plan-test-build: cannot read {argv[1]}: {type(e).__name__}: {e}", file=sys.stderr)
        return 1
    for note in notes:
        print(f"::notice::{note}", file=sys.stderr)
    print(json.dumps(matrix, separators=(",", ":")))
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
