#!/usr/bin/env python3
"""Make THIRD_PARTY_NOTICES.txt: the licences of everything in a release that is not ours.

    python3 -I .github/scripts/third_party_notices.py            # writes the file
    python3 -I .github/scripts/third_party_notices.py --check    # exit 1 if it is not up to date

The crates come from the dependency trees of the firmware (all features, for each chip) and of
em-web, as Cargo.lock has them: normal dependencies only, no build scripts' and no procedural
macros. A few of them reach no released image; that does no harm. What cargo does not know is in
EXTRAS: ported code, C code, binary libraries, fonts and the bootloaders.

Where a crate gives a choice of licences, the first one of CHOICE is taken. Each licence text comes
from the crate's package. A crate without one needs an entry in TEXTS, and the text a file in
licenses/, copied from where the entry says; for the MIT licence alone the text is put together from
the authors in Cargo.toml, with a warning. A crate this script cannot place is an error. A symbolic
link out of a crate is one too: the text of any file on this machine could be published.

The output depends only on the tree and the lockfiles, not on the machine. Needs a stable toolchain,
the sibling ember-meshcore and, for crates that are not downloaded yet, the network."""
import json
import os
import re
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
OUTPUT = ROOT / "THIRD_PARTY_NOTICES.txt"
# (where it is used, manifest, target, the root crate: None for the package of the manifest)
TREES = [
    ("nRF52840", "fw-nrf/Cargo.toml", "thumbv7em-none-eabihf", None),
    ("nRF54L15", "fw-nrf/Cargo.toml", "thumbv8m.main-none-eabihf", None),
    ("ESP32-S3", "fw-esp/Cargo.toml", "xtensa-esp32s3-none-elf", None),
    ("em-web", "Cargo.toml", "wasm32-unknown-unknown", "em-web"),
]
CHOICE = ["Apache-2.0", "MIT", "BSD-2-Clause", "BSD-3-Clause", "0BSD", "Unicode-3.0"]
APACHE = "licenses/Apache-2.0.txt"
# The licence file in a crate's package, by licence; the plain names count for any licence.
FILES = {
    "MIT": ["LICENSE-MIT"],
    "BSD-3-Clause": ["LICENSE-BSD3"],
    "0BSD": ["LICENSE-0BSD.txt"],
    "Unicode-3.0": ["LICENSE-UNICODE"],
}
PLAIN = ["LICENSE", "LICENSE.txt", "LICENSE.md"]
# Crates whose texts are elsewhere: the licence, and files of the package ("crate:") or of this
# repository.
P256 = "vendor/p256-cortex-m4-sys/P256-Cortex-M4/LICENSE.txt"
NRFXLIB = "crate:third_party/nordic/nrfxlib"
TEXTS = {
    "littlefs2-sys": ("BSD-3-Clause", ["crate:LICENSE-BSD3", "crate:littlefs/LICENSE.md"]),
    # From the .svd files in the package.
    "nrf-pac": ("BSD-3-Clause", ["licenses/nrf-pac.txt"]),
    "nrf-mpsl-sys": ("LicenseRef-Nordic-5-Clause AND BSD-3-Clause",
                     [f"{NRFXLIB}/LICENSE", f"{NRFXLIB}/mpsl/LICENSE-ATTRIBUTION.txt"]),
    "nrf-sdc-sys": ("LicenseRef-Nordic-5-Clause", [f"{NRFXLIB}/LICENSE"]),
    "p256-cortex-m4": ("MIT", [P256]),
    "p256-cortex-m4-sys": ("MIT", [P256]),
    # From src/lib.rs of the package.
    "qrcodegen-no-heap": ("MIT", ["licenses/qrcodegen-no-heap.txt"]),
    "tinyrlibc": ("BlueOak-1.0.0 AND BSD-3-Clause", ["crate:LICENCES.md"]),
}
# (name, where it is used, licence, note, texts: files, or (file, first words, last words) of a
# comment in it)
EXTRAS = [
    ("MeshCore", "all", "MIT", "the firmware's protocol and roles are ported from it",
     ["vendor/meshcore/LICENSE"]),
    ("ZephCore", "all", "MIT", "the firmware is a port of it", ["licenses/ZephCore.txt"]),
    ("Rust's core, alloc and compiler_builtins", "all", "Apache-2.0", "", [APACHE]),
    ("SdFat", "T-Deck", "MIT", "parts, ported (vendor/embedded-sdmmc)",
     [("vendor/embedded-sdmmc/src/sdcard/mod.rs", "Copyright (c)", "DEALINGS IN THE SOFTWARE.")]),
    ("Bosch BME68x Sensor API", "nRF52840", "BSD-3-Clause", "parts, ported (em-sensors)",
     [("em-sensors/src/bme680.rs", "Copyright (c)", "SUCH DAMAGE.")]),
    ("Semtech LR2021 firmware patch", "nRF54L15", "BSD-3-Clause-Clear",
     "only in the images for the AB Labs LR2021 carrier",
     [("em-radio/src/lr2021/pram.rs", "The Clear BSD License", "SUCH DAMAGE.")]),
    ("Lua 5.4.9", "T-Deck", "MIT", "modified (vendor/lua)", ["vendor/lua/LICENSE"]),
    ("Inter", "T-Deck", "OFL-1.1", "font, as bitmaps", ["em-ui/fonts/src/OFL-Inter.txt"]),
    ("JetBrains Mono", "T-Deck", "OFL-1.1", "font, as bitmaps",
     ["em-ui/fonts/src/OFL-JetBrainsMono.txt"]),
    ("Mbed TLS", "ESP32-S3", "Apache-2.0", "in mbedtls-rs-sys", [APACHE]),
    ("Espressif's WiFi, Bluetooth, coexistence and PHY libraries", "ESP32-S3", "Apache-2.0",
     "binary, in esp-wifi-sys-esp32s3; Copyright Espressif Systems", [APACHE]),
    # From README of esp-idf's components/wpa_supplicant.
    ("wpa_supplicant", "ESP32-S3", "BSD-3-Clause", "in Espressif's WiFi libraries",
     ["licenses/wpa_supplicant.txt"]),
    # From FreeBSD's sys/net80211/ieee80211.c. ESP-IDF's docs/en/COPYRIGHT.rst names both.
    ("FreeBSD net80211", "ESP32-S3", "BSD-2-Clause", "in Espressif's WiFi libraries",
     ["licenses/net80211.txt"]),
    ("ESP-IDF second-stage bootloader", "ESP32-S3", "Apache-2.0",
     "in the -merged.bin images; Copyright Espressif Systems", [APACHE]),
    # From https://github.com/oltaco/Adafruit_nRF52_Bootloader_OTAFIX. GDFU's is in the bundle.
    ("Adafruit nRF52 bootloader, OTAFIX", "tools bundle", "MIT",
     "the update-otafix packages; for GDFU's see gdfu-LICENSE.txt in the bundle",
     ["licenses/OTAFIX.txt"]),
]
MIT = """Permission is hereby granted, free of charge, to any person obtaining a copy of this software and
associated documentation files (the "Software"), to deal in the Software without restriction,
including without limitation the rights to use, copy, modify, merge, publish, distribute,
sublicense, and/or sell copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all copies or substantial
portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT
NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND
NONINFRINGEMENT. IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES
OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN
CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE."""
HEAD = """EmberMesh: third-party notices

EmberMesh is under the MIT licence (the file LICENSE). Its firmware images and tools also contain the
software below, under the licences given here. Not every image contains all of it.

Two things to know before you reuse an image:
- The nRF52840 and nRF54L15 images contain binary libraries of Nordic Semiconductor. They may only
  be used with a chip of Nordic Semiconductor, and must not be reverse engineered, decompiled,
  modified or disassembled (LicenseRef-Nordic-5-Clause, below).
- The names of the authors and companies below may not be used to advertise a product made from this
  software without their permission.

This file is made by .github/scripts/third_party_notices.py. Do not edit it."""


def crates(manifest, target, root):
    """The packages (as `cargo metadata` gives them) that code for `target` can contain."""
    out = subprocess.run(["cargo", "metadata", "--locked", "--all-features", "--format-version", "1",
                          "--filter-platform", target, "--manifest-path", manifest],
                         cwd=ROOT, check=True, stdout=subprocess.PIPE,
                         env={**os.environ, "RUSTUP_TOOLCHAIN": "stable"}).stdout
    meta = json.loads(out)
    packages = {p["id"]: p for p in meta["packages"]}
    nodes = {n["id"]: n for n in meta["resolve"]["nodes"]}
    todo = [i for i in meta["workspace_members"] if root in (None, packages[i]["name"])]
    seen = set()
    while todo:
        i = todo.pop()
        if i in seen or any("proc-macro" in t["kind"] for t in packages[i]["targets"]):
            continue
        seen.add(i)
        todo += [d["pkg"] for d in nodes[i]["deps"] if any(k["kind"] is None for k in d["dep_kinds"])]
    return [packages[i] for i in seen]


def is_ours(package):
    """A crate of this repository or of ember-meshcore beside it, not a copy in a vendor/."""
    path = Path(package["manifest_path"])
    return package["source"] is None and "vendor" not in path.relative_to(ROOT.parent).parts


def choose(expression):
    """The licences to follow for an SPDX expression: one of each choice, all that AND joins."""
    chosen = []
    for part in re.split(r"\s+AND\s+", expression):
        options = [o.strip() for o in re.split(r"\s+OR\s+|/", part.strip("() "))]
        known = [c for c in CHOICE if c in options]
        if not known:
            raise SystemExit(f"third_party_notices: no known licence in \"{expression}\"")
        chosen.append(known[0])
    return chosen


def read(path, home=ROOT):
    """The text of a file in `home`, the directory of a crate or of this repository."""
    if not path.resolve().is_relative_to(home.resolve()):
        raise SystemExit(f"third_party_notices: {path} is a link to a file outside {home}")
    return path.read_text(encoding="utf-8")


def comment(path, first, last):
    """The part of the `//!` comment of `path`, or of a quotation in it, from the line that starts
    with `first` to the one that ends with `last`."""
    lines = [re.sub(r"^//! ?(> ?)?", "", line) for line in read(ROOT / path).splitlines()]
    start = next(i for i, line in enumerate(lines) if line.startswith(first))
    end = next(i for i in range(start, len(lines)) if lines[i].endswith(last))
    return "\n".join(lines[start:end + 1])


def crate_texts(package):
    """(licence, texts) of a crate."""
    name, home = package["name"], Path(package["manifest_path"]).parent
    if name in TEXTS:
        licence, files = TEXTS[name]
        return licence, [read(home / f[len("crate:"):], home) if f.startswith("crate:")
                         else read(ROOT / f) for f in files]
    if not package["license"]:
        raise SystemExit(f"third_party_notices: {name} names no licence: read its terms, then add it to TEXTS")
    chosen, texts = choose(package["license"]), []
    for licence in chosen:
        if licence == "Apache-2.0":
            texts.append(read(ROOT / APACHE))
            continue
        plain = PLAIN if len(chosen) == 1 else []
        found = [home / f for f in FILES.get(licence, []) + plain if (home / f).is_file()]
        if found:
            texts.append(read(found[0], home))
        elif licence == "MIT" and package["authors"]:
            authors = ", ".join(re.sub(r"\s*<.*?>", "", a) for a in package["authors"])
            print(f"::warning::{name} has no licence file: its MIT text names the authors of its "
                  f"Cargo.toml, {authors}")
            texts.append(f"Copyright (c) {authors}\n\n{MIT}")
        elif licence != "0BSD":  # 0BSD asks for no notice
            raise SystemExit(f"third_party_notices: {name} has no {licence} text: add it to TEXTS")
    # Apache-2.0, section 4(d).
    texts += [read(f, home) for f in sorted(home.iterdir()) if f.name.upper().startswith("NOTICE")]
    return " AND ".join(chosen), texts


def tidy(text):
    return "\n".join(line.rstrip() for line in text.expandtabs().strip("\r\n").splitlines()).strip("\n")


def notices():
    used = {}
    for where, manifest, target, root in TREES:
        for package in crates(manifest, target, root):
            if not is_ours(package):
                key = (package["name"], package["version"])
                used.setdefault(key, (package, []))[1].append(where)
    components = []  # (title, where, licence, note, texts)
    for name, where, licence, note, sources in EXTRAS:
        texts = [comment(*s) if isinstance(s, tuple) else read(ROOT / s) for s in sources]
        components.append((name, where, licence, note, texts))
    for (name, version), (package, where) in sorted(used.items()):
        licence, texts = crate_texts(package)
        note = "modified" if package["source"] is None else ""  # a crate in vendor/
        components.append((f"{name} {version}", ", ".join(where), licence, note, texts))

    order, covers = [], {}  # each text once, whatever its line breaks
    for title, _, _, _, texts in components:
        for text in map(tidy, texts):
            key = " ".join(text.split())
            if key not in covers:
                covers[key] = (text, [])
                order.append(key)
            if title not in covers[key][1]:
                covers[key][1].append(title)

    rule = "=" * 80
    out = [HEAD, "", rule, "1. What is in it, where, and under which licence", rule, ""]
    for title, where, licence, note, _ in components:
        out.append(f"{title} ({where}): {licence}" + (f"; {note}" if note else ""))
    out += ["", rule, "2. The licences", rule]
    for key in order:
        text, titles = covers[key]
        out += ["", "-" * 80, *wrap("For " + ", ".join(titles)), "-" * 80, "", text]
    return "\n".join(out) + "\n"


def wrap(text, width=80):
    lines = [""]
    for word in text.split():
        if lines[-1] and len(lines[-1]) + 1 + len(word) > width:
            lines.append("")
        lines[-1] += (" " if lines[-1] else "") + word
    return lines


def main(argv):
    if argv not in ([], ["--check"]):
        raise SystemExit("usage: third_party_notices.py [--check]")
    made = notices().encode()
    if not argv:
        OUTPUT.write_bytes(made)
        return 0
    if not OUTPUT.is_file() or OUTPUT.read_bytes() != made:
        print("::error::THIRD_PARTY_NOTICES.txt is not up to date: run "
              "`python3 -I .github/scripts/third_party_notices.py` and commit the file")
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
