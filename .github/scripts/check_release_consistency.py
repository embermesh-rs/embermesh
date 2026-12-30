#!/usr/bin/env python3
"""Pin release-manifest.py to collect-assets.sh.

    python3 -I .github/scripts/check_release_consistency.py [--boards <boards.json>]

Runs collect-assets.sh over stub files shaped like the release inputs (an xtask output directory,
the nRF54 tools, the signed ESP32-S3 files, the maint and wipe packages, the OTAFIX and GDFU
updater packages the locks name and em-web.tar.gz), then
release-manifest.py over what it collected, and checks that
  - every collected file is listed in the manifest, or is on the short list below of files that
    are published but deliberately not listed;
  - every published image carries the tag before its suffix;
  - every listed file exists: directly in dist, or as a member of the tools bundle;
  - the manifest and SHA256SUMS cover the same files;
  - with --boards (the output of `cargo xtask list --json`), check-release-boards.py accepts the
    collected files, as the release workflow runs it: only released and untested boards; and
    release-notes.sh names the licence files.
  - LICENSE, THIRD_PARTY_NOTICES.txt and Lua's licence are published unchanged, on their own and in
    the tools bundle.
A file that collect-assets.sh starts to publish, or that the manifest table starts to list, without
the other side changing makes this fail. Standard library only; no key, no network.
"""

import argparse
import fnmatch
import json
import os
import subprocess
import sys
import tarfile
import tempfile
import zipfile

HERE = os.path.dirname(os.path.abspath(__file__))
TAG = "v9.9.9.9-rc.9"
# Published, but not a flashable image: the nRF54 .elf files (debug symbols), the nRF54 flashing
# tools, the tools bundle (its members are listed one by one) and the checksums.
NOT_LISTED = ["*.elf", "embermesh-nrf54-tools-*.tar.gz", f"embermesh-tools-{TAG}.tar.gz", "SHA256SUMS"]

ROLES = ["repeater", "companion", "room_server", "sensor", "kiss"]
LOCK = os.path.join(HERE, "..", "otafix.lock")
GDFU_LOCK = os.path.join(HERE, "..", "gdfu.lock")
# Published name -> the file in the repository.
LICENSES = {name: os.path.join(HERE, "..", "..", path) for name, path in (
    ("LICENSE", "LICENSE"), ("THIRD_PARTY_NOTICES.txt", "THIRD_PARTY_NOTICES.txt"),
    ("LICENSE-lua.txt", "vendor/lua/LICENSE"))}
SD_REQ = {"S140 6.1.1": 0x00B6, "S140 7.3.0": 0x0123}


def put(path, data=None):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "wb") as f:
        f.write(os.path.basename(path).encode() if data is None else data)


def dfu(path, image="application", sd_req=182):
    manifest = {"manifest": {image: {"init_packet_data": {"softdevice_req": [sd_req]}}}}
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with zipfile.ZipFile(path, "w") as z:
        z.writestr("manifest.json", json.dumps(manifest))


def stub_inputs(root):
    out, tools, esp, maint, emweb, otafix, gdfu = (
        os.path.join(root, d) for d in ("out", "fw-nrf/tools", "esp", "maint", "emweb", "otafix", "gdfu"))
    for board in ("xiao_nrf52840", "heltec_t1", "heltec_t096", "lilygo_techo", "rak3401_1w", "rak4631",
                  "seeed_sensecap_solar", "heltec_t114",
                  "seeed_wio_tracker_l1", "rak_wismesh_tag",
                  "elecrow_thinknode_m3", "elecrow_thinknode_m1", "lilygo_techo_lite"):
        for role in ROLES:
            put(os.path.join(out, f"{board}_{role}.uf2"))
            dfu(os.path.join(out, f"{board}_{role}-ota.zip"))
        dfu(os.path.join(maint, f"{board}_maint-ota.zip"))
        dfu(os.path.join(maint, f"{board}_wipe-ota.zip"))
        put(os.path.join(maint, f"{board}_WIPE-identity-and-contacts.uf2"))
    # The Seeed T1000-E builds the repeater and companion only, and its tool images.
    for role in ("repeater", "companion"):
        put(os.path.join(out, f"seeed_t1000e_{role}.uf2"))
        dfu(os.path.join(out, f"seeed_t1000e_{role}-ota.zip"))
    dfu(os.path.join(maint, "seeed_t1000e_maint-ota.zip"))
    dfu(os.path.join(maint, "seeed_t1000e_wipe-ota.zip"))
    put(os.path.join(maint, "seeed_t1000e_WIPE-identity-and-contacts.uf2"))
    with open(LOCK, encoding="utf-8") as f:
        lock = json.load(f)
    for e in lock["entries"]:
        dfu(os.path.join(otafix, f"{e['file']}_update-otafix-{lock['version']}.zip"), "bootloader",
            SD_REQ[e["softdevice"]])
    with open(GDFU_LOCK, encoding="utf-8") as f:
        lock = json.load(f)
    for e in lock["entries"]:
        dfu(os.path.join(gdfu, f"{e['file']}_{e['band']}_update-{lock['version']}.zip"), "bootloader",
            SD_REQ[e["softdevice"]])
    for role in ROLES:
        for ext in ("hex", "elf"):
            put(os.path.join(out, f"xiao_nrf54l15_{role}.{ext}"))
    # Files that must never be published: collect-assets.sh must not pick them up.
    for name in ("xiao_nrf54l15_companion-dev.hex", "p256_selftest.uf2", "bringup.uf2", "bringup_t1000e.uf2",
                 "xiao_nrf52840_maint.uf2", "xiao_nrf52840_companion-dmg-test.uf2",
                 "xiao_nrf52840_repeater-ext-probe.uf2", "xiao_nrf52840_repeater-ext-probe-ota.zip",
                 "xiao_nrf52840_companion-rx-fix-8b5.uf2", "xiao_nrf52840_companion-rx-fix-8b5-ota.zip",
                 "xiao_nrf52840_repeater-rx-fix-8b5.uf2", "xiao_nrf52840_repeater-rx-fix-8b5-ota.zip",
                 "xiao_nrf54l15_repeater-ext-probe.hex", "xiao_nrf54l15_repeater-ext-probe.elf",
                 "xiao_nrf52840_wipe.uf2", "xiao_nrf52840_wipe-ota.zip",
                 "xiao_nrf52840_WIPE-identity-and-contacts.uf2"):
        put(os.path.join(out, name))
    for ext in (".ota", "-merged.bin"):
        put(os.path.join(esp, f"xiao_esp32s3_repeater-ext-probe{ext}"))
    for board in ("xiao_esp32s3", "rak3112", "lilygo_tbeam_1w", "station_g2"):
        for role in ("companion", "repeater", "room_server", "repeater_uplink", "room_server_uplink",
                     "sensor", "kiss", "observer"):
            put(os.path.join(esp, f"{board}_{role}-merged.bin"))
            put(os.path.join(esp, f"{board}_{role}.ota"))
        put(os.path.join(esp, f"{board}_repeater_bridge_rs232-merged.bin"))
    for board in ("heltec_v3", "heltec_v4", "heltec_v4r8", "lilygo_tbeam_supreme"):
        for role in ("companion", "repeater", "room_server", "sensor", "kiss", "observer"):
            put(os.path.join(esp, f"{board}_{role}-merged.bin"))
        for role in ("companion", "repeater", "room_server", "observer"):
            put(os.path.join(esp, f"{board}_{role}.ota"))
        put(os.path.join(esp, f"{board}_repeater_uplink-merged.bin"))
    put(os.path.join(esp, "lilygo_tdeck_companion-merged.bin"))
    put(os.path.join(esp, "lilygo_tdeck_companion.ota"))
    put(os.path.join(esp, "lilygo_tdeck_ui_stress-merged.bin"))
    # The unreleased LR2021 carrier's images must never be collected.
    for role in ("companion", "repeater"):
        for ext in ("hex", "elf"):
            put(os.path.join(out, f"ablabs_xiao_nrf54l15_lr2021_{role}.{ext}"))
    for name in ("nrf54-backup.sh", "nrf54-common.sh", "nrf54-flash.sh", "nrf54-recover.sh",
                 "elf-guard.py", "words2bin.py"):
        put(os.path.join(tools, name))
    put(os.path.join(emweb, "em-web.tar.gz"))
    return out, tools, esp, maint, emweb, otafix, gdfu


def release_notes(root, boards):
    """What release-notes.sh prints for the tag, in a throwaway repository that has it."""
    repo = os.path.join(root, "notes")
    # No configuration of the user's or the system's: it could ask to sign.
    env = {"PATH": os.environ.get("PATH", ""), "GIT_CONFIG_GLOBAL": os.devnull, "GIT_CONFIG_NOSYSTEM": "1"}
    for name in ("AUTHOR", "COMMITTER"):
        env[f"GIT_{name}_NAME"], env[f"GIT_{name}_EMAIL"] = "test", "test@example.invalid"
    for args in (["init", "-q", repo], ["-C", repo, "commit", "-q", "--allow-empty", "-m", "test: x"],
                 ["-C", repo, "tag", TAG]):
        subprocess.run(["git", *args], env=env, check=True)
    return subprocess.run(["bash", "--noprofile", "--norc", os.path.join(HERE, "release-notes.sh"), TAG,
                           os.path.abspath(boards), "e" * 40], cwd=repo, env=env, capture_output=True, text=True, check=True).stdout


def main():
    ap = argparse.ArgumentParser(description="Pin release-manifest.py to collect-assets.sh.")
    ap.add_argument("--boards", help="the output of `cargo xtask list --json`, for check-release-boards.py")
    args = ap.parse_args()
    failures = []
    with tempfile.TemporaryDirectory() as root:
        out, tools, esp, maint, emweb, otafix, gdfu = stub_inputs(root)
        dist = os.path.join(root, "dist")
        subprocess.run(["bash", "--noprofile", "--norc", os.path.join(HERE, "collect-assets.sh"),
                        out, tools, TAG, dist, esp, maint, emweb, otafix, LOCK, gdfu, GDFU_LOCK], check=True)
        env = {"PATH": os.environ.get("PATH", ""), "GITHUB_SHA": "c" * 40, "EMBER_MESHCORE_SHA": "e" * 40,
               "EM_OTA_PUBKEY": "d" * 64, "SOURCE_DATE_EPOCH": "0"}
        r = subprocess.run([sys.executable, "-I", os.path.join(HERE, "release-manifest.py"), dist, TAG, LOCK, GDFU_LOCK],
                           env=env, capture_output=True, text=True, check=False)
        if r.returncode != 0:
            sys.exit(f"release-manifest.py failed over the collected files:\n{r.stderr}")
        listed = {f["path"] for f in json.loads(r.stdout)["files"]}

        collected = sorted(os.path.relpath(os.path.join(d, n), dist)
                           for d, _, names in os.walk(dist) for n in names)
        with tarfile.open(os.path.join(dist, f"embermesh-tools-{TAG}.tar.gz")) as t:
            members = {m.name for m in t.getmembers()}
            bundled = {name: t.extractfile(f"tools/{name}").read() for name in LICENSES}
        for name, source in LICENSES.items():
            with open(source, "rb") as f, open(os.path.join(dist, name), "rb") as g:
                if not f.read() == g.read() == bundled[name]:
                    failures.append(f"{name} is not {os.path.normpath(source)}")

        for c in collected:
            if c not in listed and not any(fnmatch.fnmatchcase(c, p) for p in NOT_LISTED):
                failures.append(f"collected but not in the manifest: {c}")
        for p in sorted(listed):
            if p.startswith("tools/"):
                if p not in members:
                    failures.append(f"listed but not in the tools bundle: {p}")
            elif p not in collected:
                failures.append(f"listed but not collected: {p}")
        for c in collected:
            if c.endswith((".uf2", ".zip", ".hex", ".elf", ".ota", ".bin")) and f"-{TAG}" not in c:
                failures.append(f"an image without the tag in its name: {c}")
        for p in NOT_LISTED:
            if not any(fnmatch.fnmatchcase(c, p) for c in collected):
                failures.append(f"on the not-listed list but not collected (stale entry): {p}")
        sums = {line.split(None, 1)[1].strip() for line in
                open(os.path.join(dist, "SHA256SUMS"), encoding="utf-8")}
        if sums != {c for c in collected if c != "SHA256SUMS"}:
            failures.append("SHA256SUMS does not list exactly the collected files")
        for c in collected:
            if any(bad in c for bad in ("ablabs_xiao_nrf54l15_lr2021", "_bridge_", "_maint", "_wipe", "_WIPE",
                                        "update-otafix", "update-gdfu", "gdfu-LICENSE", "-dev", "selftest", "bringup", "dmg", "ui_stress",
                                        "ext-probe", "rx-fix-8b5")):
                failures.append(f"a file that must not be published was collected: {c}")

        if args.boards:
            r = subprocess.run([sys.executable, "-I", os.path.join(HERE, "check-release-boards.py"),
                                args.boards, dist, TAG], capture_output=True, text=True, check=False)
            if r.returncode != 0:
                failures.append(f"check-release-boards.py refused the collected files:\n{r.stdout}{r.stderr}")
            notes = release_notes(root, args.boards)
            failures += [f"release-notes.sh does not name {n}" for n in LICENSES if f"`{n}`" not in notes]
        else:
            print("no --boards: check-release-boards.py was not run over the collected files")

        print(f"collected {len(collected)} files, the manifest lists {len(listed)}")
    if failures:
        sys.exit("\n".join(["release consistency check failed:"] + failures))
    print("collect-assets.sh and release-manifest.py agree")


main()
