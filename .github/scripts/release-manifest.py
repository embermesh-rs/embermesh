#!/usr/bin/env python3
"""Print the release manifest.json for the files collect-assets.sh put in a dist directory.

    python3 -I .github/scripts/release-manifest.py <dist dir> <tag> <otafix.lock> <gdfu.lock> > dist/manifest.json

An explicit name table, like collect-assets.sh (an image is <bin>-<tag><suffix>): a file in the
table that is missing is an error, and a file not in the table is not listed. Size and sha256 are of
the file as published; the tools/ entries are those of the files inside embermesh-tools-<tag>.tar.gz
(which must hold exactly the expected ones: per nRF52 board the maint package (kind "maint-dfu"),
the wipe package ("wipe-dfu") and the wipe UF2 ("wipe-uf2"); the OTAFIX bootloader updater packages
the lock names ("otafix-dfu", with a `bootloader` object made from the lock); the GDFU ones likewise
("gdfu-dfu", whose `bootloader` object also has the radio `band`) with GDFU's licence,
tools/gdfu-LICENSE.txt (kind "license"); our licence, the third-party notices and Lua's licence,
tools/LICENSE, tools/THIRD_PARTY_NOTICES.txt and tools/LICENSE-lua.txt (the same kind; also
published on their own, without tools/); and tools/em-web.tar.gz, kind "em-web"; board and role are
null where they do not apply). The nRF52 DFU entries carry sdReq, read from the zip's own
manifest.json (for a bootloader package it must be the one SoftDevice the lock names).

GDFU has its own kind because a flasher drops the kinds it does not know: one that does not know
GDFU must not offer it as OTAFIX.

Environment: GITHUB_SHA (40 hex, the commit), EMBER_MESHCORE_SHA (40 hex, the commit of the protocol
library ember-meshcore every image was built with: `emberMeshcoreCommit`), EM_OTA_PUBKEY (64 hex, the
ESP OTA key the images were built with), SOURCE_DATE_EPOCH (optional, the "created" time; otherwise
now). A reader of format 1 ignores fields it does not know (the web flasher does), so a new field
such as `emberMeshcoreCommit` needs no new format.
Standard library only. The signature is made over the exact bytes of the output (xtask
sign-manifest); this script never sees a key.
"""

import datetime
import hashlib
import importlib.util
import io
import json
import os
import re
import sys
import tarfile
import zipfile

MAX_SIZE = 64 * 1024 * 1024  # the site refuses larger files
MAINT_PROTOCOL = 1  # em-maint PROTOCOL_VERSION
WIPE_UF2 = "{prefix}_WIPE-identity-and-contacts.uf2"
TAG_RE = re.compile(r"^v([0-9]+\.[0-9]+\.[0-9]+\.[0-9]+)(-rc\.[0-9]+)?$")

# file-name prefix -> manifest board name
NRF52_BOARDS = {
    "xiao_nrf52840": "xiao-nrf52840",
    "heltec_t1": "heltec-t1",
    "heltec_t096": "heltec-t096",
    "lilygo_techo": "lilygo-techo",
    "rak3401_1w": "rak3401-1w",
    "rak4631": "rak4631",
    "seeed_t1000e": "seeed-t1000e",  # repeater and companion only, as the RAK3401
    "seeed_sensecap_solar": "seeed-sensecap-solar",  # untested
    "heltec_t114": "heltec-t114",  # untested
    "seeed_wio_tracker_l1": "seeed-wio-tracker-l1",  # untested
    "rak_wismesh_tag": "rak-wismesh-tag",  # untested
    "elecrow_thinknode_m3": "elecrow-thinknode-m3",  # untested
    "elecrow_thinknode_m1": "elecrow-thinknode-m1",  # untested
    "lilygo_techo_lite": "lilygo-techo-lite",  # untested
}
# file-name prefix -> manifest board name, the ESP32-S3 boards with every ESP_MERGED and ESP_OTA role
ESP_BOARDS = {
    "xiao_esp32s3": "xiao-esp32s3",
    "rak3112": "rak3112",  # untested
    "lilygo_tbeam_1w": "lilygo-tbeam-1w",
    "station_g2": "station-g2",  # untested
}
# The Heltec WiFi LoRa 32 boards and the LilyGo T-Beam Supreme (all untested): the six node roles,
# without the uplink images.
HELTEC_BOARDS = {
    "heltec_v3": "heltec-v3",
    "heltec_v4": "heltec-v4",
    "heltec_v4r8": "heltec-v4r8",
    "lilygo_tbeam_supreme": "lilygo-tbeam-supreme",
}
HELTEC_MERGED = ["companion", "repeater", "room_server", "sensor", "kiss", "observer"]
HELTEC_OTA = ["companion", "repeater", "room_server", "observer"]
# The LilyGo T-Deck (released) has the companion only.
TDECK_PREFIX, TDECK_BOARD = "lilygo_tdeck", "lilygo-tdeck"
# file-name role -> manifest role (the names `cargo xtask` uses)
ROLE = {
    "repeater": "repeater",
    "companion": "companion",
    "room_server": "room-server",
    "sensor": "sensor",
    "kiss": "kiss",
    "repeater_uplink": "repeater-uplink",
    "room_server_uplink": "room-server-uplink",
    "observer": "observer",
}
NRF52_ROLES = ["repeater", "companion", "room_server", "sensor", "kiss"]
# The boards with the repeater and companion only.
RAK_ROLES = ["repeater", "companion"]
RAK_ROLE_BOARDS = ("rak3401_1w", "seeed_t1000e")
NRF54_ROLES = ["repeater", "companion", "room_server", "sensor", "kiss"]
ESP_MERGED = ["companion", "repeater", "room_server", "repeater_uplink",
              "room_server_uplink", "sensor", "kiss", "observer"]
ESP_OTA = ["companion", "repeater", "room_server", "repeater_uplink",
           "room_server_uplink", "observer"]


def table(tag):
    """Yield (path, kind, board, role) for every file of the release <tag>, in a fixed order."""
    for prefix, board in NRF52_BOARDS.items():
        roles = RAK_ROLES if prefix in RAK_ROLE_BOARDS else NRF52_ROLES
        for r in roles:
            yield f"{prefix}_{r}-{tag}.uf2", "nrf-uf2", board, ROLE[r]
            yield f"{prefix}_{r}-{tag}-ota.zip", "nrf-dfu", board, ROLE[r]
    for r in NRF54_ROLES:
        yield f"xiao_nrf54l15_{r}-{tag}.hex", "nrf54-hex", "xiao-nrf54l15", ROLE[r]
    for prefix, board in ESP_BOARDS.items():
        for r in ESP_MERGED:
            yield f"{prefix}_{r}-{tag}-merged.bin", "esp-merged", board, ROLE[r]
        for r in ESP_OTA:
            yield f"{prefix}_{r}-{tag}.ota", "esp-ota", board, ROLE[r]
    for prefix, board in HELTEC_BOARDS.items():
        for r in HELTEC_MERGED:
            yield f"{prefix}_{r}-{tag}-merged.bin", "esp-merged", board, ROLE[r]
        for r in HELTEC_OTA:
            yield f"{prefix}_{r}-{tag}.ota", "esp-ota", board, ROLE[r]
    yield f"{TDECK_PREFIX}_companion-{tag}-merged.bin", "esp-merged", TDECK_BOARD, ROLE["companion"]
    yield f"{TDECK_PREFIX}_companion-{tag}.ota", "esp-ota", TDECK_BOARD, ROLE["companion"]
    for name in LICENSES:
        yield name, "license", None, None


def tool_table():
    """Yield (name inside the tools bundle, kind, board) for the tool images."""
    for prefix, board in NRF52_BOARDS.items():
        yield f"tools/{prefix}_maint-ota.zip", "maint-dfu", board
        yield f"tools/{prefix}_wipe-ota.zip", "wipe-dfu", board
        yield "tools/" + WIPE_UF2.format(prefix=prefix), "wipe-uf2", board


def load_lock(path, script="otafix_lock"):
    """The lock checked by `script`.py (next to this script)."""
    spec = importlib.util.spec_from_file_location(
        script, os.path.join(os.path.dirname(os.path.abspath(__file__)), f"{script}.py"))
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    try:
        return mod.load(path)
    except mod.LockError as e:
        die(f"{script.replace('_', '.')}: {e}")


EM_WEB = "tools/em-web.tar.gz"  # the web flasher's wasm package, in the tools bundle
GDFU_LICENSE = "tools/gdfu-LICENSE.txt"  # the licence of the GDFU binaries in the bundle
# Published on their own and in the bundle: our licence, those of the third-party code in the images,
# and Lua's (in the T-Deck images).
LICENSES = ("LICENSE", "THIRD_PARTY_NOTICES.txt", "LICENSE-lua.txt")


def die(msg):
    sys.exit(f"release-manifest: {msg}")


def sd_req(path, data=None, image="application"):
    """The SoftDevice ids a DFU zip requires, from its own manifest.json (the `image` entry).
    `data` is the zip's bytes if it is not a file."""
    try:
        with zipfile.ZipFile(io.BytesIO(data) if data is not None else path) as z:
            m = json.loads(z.read("manifest.json"))
        ids = m["manifest"][image]["init_packet_data"]["softdevice_req"]
    except (OSError, KeyError, TypeError, ValueError, zipfile.BadZipFile) as e:
        die(f"{path}: no softdevice_req in the DFU manifest ({e!r})")
    if not (isinstance(ids, list) and ids and all(type(i) is int and 0 <= i <= 0xFFFF for i in ids)):
        die(f"{path}: softdevice_req is not a list of 16-bit ids")
    return ids


def entry(path, data, kind, board, role):
    if not 0 < len(data) <= MAX_SIZE:
        die(f"{path}: size {len(data)} is not in 1..{MAX_SIZE}")
    return {"path": path, "size": len(data), "sha256": hashlib.sha256(data).hexdigest(),
            "kind": kind, "board": board, "role": role}


def main():
    if len(sys.argv) != 5:
        die("usage: release-manifest.py <dist dir> <tag> <otafix.lock> <gdfu.lock>")
    dist, tag, lock_path, gdfu_path = sys.argv[1:]
    lock = load_lock(lock_path)
    gdfu = load_lock(gdfu_path, "gdfu_lock")
    m = TAG_RE.match(tag)
    if not m:
        die(f"tag {tag!r} is not v<a.b.c.d>[-rc.<n>]")
    commit = os.environ.get("GITHUB_SHA", "")
    if not re.fullmatch(r"[0-9a-f]{40}", commit):
        die("GITHUB_SHA is not 40 lowercase hex digits")
    library = os.environ.get("EMBER_MESHCORE_SHA", "")
    if not re.fullmatch(r"[0-9a-f]{40}", library):
        die("EMBER_MESHCORE_SHA is not 40 lowercase hex digits")
    ota_key = os.environ.get("EM_OTA_PUBKEY", "").strip().lower()
    if not re.fullmatch(r"[0-9a-f]{64}", ota_key):
        die("EM_OTA_PUBKEY is not 64 hex digits")
    epoch = os.environ.get("SOURCE_DATE_EPOCH")
    when = (datetime.datetime.fromtimestamp(int(epoch), datetime.timezone.utc) if epoch
            else datetime.datetime.now(datetime.timezone.utc))

    files = []
    for name, kind, board, role in table(tag):
        path = os.path.join(dist, name)
        try:
            with open(path, "rb") as f:
                data = f.read(MAX_SIZE + 1)
        except OSError as e:
            die(f"{name}: {e.strerror}")
        e = entry(name, data, kind, board, role)
        if kind == "nrf-dfu":
            e["dfu"] = {"sdReq": sd_req(path)}
        files.append(e)

    # The tool images, the bootloader updaters and em-web, from inside the tools bundle: exactly the
    # expected members.
    bundle = os.path.join(dist, f"embermesh-tools-{tag}.tar.gz")
    expected = {name: (kind, board, None) for name, kind, board in tool_table()}
    for kind, pins in (("otafix-dfu", lock), ("gdfu-dfu", gdfu)):
        for e in pins["entries"]:
            expected[f"tools/{e['package']}"] = (kind, e["board"], (pins, e))
    expected[GDFU_LICENSE] = ("license", None, None)
    expected.update({f"tools/{name}": ("license", None, None) for name in LICENSES})
    expected[EM_WEB] = ("em-web", None, None)
    try:
        with tarfile.open(bundle, "r:gz") as t:
            members = t.getmembers()
            names = [x.name for x in members]
            if sorted(names) != sorted(expected) or not all(x.isreg() for x in members):
                die(f"{bundle} must hold exactly {sorted(expected)} as regular files, has {sorted(names)}")
            for x in sorted(members, key=lambda x: x.name):
                data = t.extractfile(x).read(MAX_SIZE + 1)
                kind, board, pin = expected[x.name]
                e = entry(x.name, data, kind, board, None)
                if kind == "maint-dfu":
                    e["maintProtocol"] = MAINT_PROTOCOL
                elif kind == "wipe-dfu":
                    e["dfu"] = {"sdReq": sd_req(x.name, data)}
                elif kind in ("otafix-dfu", "gdfu-dfu"):
                    pins, pin = pin
                    ids = sd_req(x.name, data, "bootloader")
                    if ids != [pin["sd_req"]]:
                        die(f"{x.name}: sdReq {ids} is not the {pin['softdevice']} id {pin['sd_req']} the lock pins")
                    e["dfu"] = {"sdReq": ids}
                    e["bootloader"] = {"name": pins["name"], "version": pins["version"],
                                       "boardId": pin["board_id"], "softdevice": pin["softdevice"],
                                       "upstreamUrl": pin["url"], "upstreamSha256": pin["sha256"],
                                       "replacesBoardIds": pin["replaces_board_ids"]}
                    if kind == "gdfu-dfu":
                        e["bootloader"]["band"] = pin["band"]
                files.append(e)
    except (OSError, tarfile.TarError) as e:
        die(f"{bundle}: {e}")

    paths = [f["path"] for f in files]
    if len(set(paths)) != len(paths):
        die("duplicate path")
    if not all(re.fullmatch(r"(tools/)?[A-Za-z0-9._-]+", p) for p in paths):
        die("a path does not match the site's rule")

    manifest = {"format": 1, "tag": tag, "version": tag.removeprefix("v"), "prerelease": m.group(2) is not None,
                "commit": commit, "emberMeshcoreCommit": library, "created": when.strftime("%Y-%m-%dT%H:%M:%SZ"),
                "otaKey": ota_key, "files": files}
    sys.stdout.write(json.dumps(manifest, indent=1) + "\n")


if __name__ == "__main__":
    main()
