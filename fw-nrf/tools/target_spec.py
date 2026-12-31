#!/usr/bin/env python3
"""Writes `targets/thumbv7em-none-eabihf.json`, the compiler's own target of that name without the
frame pointer in every function. Run it from `fw-nrf`, whose toolchain it asks.

    python3 -I tools/target_spec.py            # writes the file
    python3 -I tools/target_spec.py --check    # exit 1 if it is not up to date

Run it after a change of the pinned nightly: the compiler's own target can change with it.
"""

import json
import subprocess
import sys
from pathlib import Path

TARGET = "thumbv7em-none-eabihf"
FILE = Path(__file__).resolve().parent.parent / "targets" / f"{TARGET}.json"


def without_frame_pointer(builtin):
    """The text of our file for the target `builtin` (parsed)."""
    if builtin.get("frame-pointer") != "always":
        raise SystemExit(f"target_spec: the compiler's {TARGET} no longer forces a frame pointer: "
                         "use it, and remove our file")
    spec = {**builtin, "frame-pointer": "may-omit"}
    # What rustc's own documentation says about its target. It does not hold for ours.
    spec.pop("metadata", None)
    return json.dumps(spec, indent=2) + "\n"


def main(args):
    if args not in ([], ["--check"]):
        raise SystemExit("usage: target_spec.py [--check]")
    out = subprocess.run(["rustc", "-Z", "unstable-options", "--print", "target-spec-json",
                          "--target", TARGET],
                         cwd=FILE.parent.parent, capture_output=True, text=True, check=False)
    if out.returncode:
        raise SystemExit(f"target_spec: rustc failed:\n{out.stderr}")
    want = without_frame_pointer(json.loads(out.stdout))
    if not args:
        FILE.write_text(want, encoding="utf-8")
    elif not FILE.is_file() or FILE.read_text(encoding="utf-8") != want:
        raise SystemExit(f"target_spec: {FILE.name} is not the compiler's target without the frame "
                         "pointer. Run `python3 -I tools/target_spec.py` in fw-nrf and commit the file")


if __name__ == "__main__":
    main(sys.argv[1:])
