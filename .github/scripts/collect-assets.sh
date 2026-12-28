#!/usr/bin/env bash
# Pick the files a release publishes from the xtask output (fw-nrf/out), and put them (and the
# nRF54 tools) in a directory. An explicit list, no globs: a missing image is an error, and a
# debug-only image (bring-up, p256_selftest, -dev) can never be published by accident.
#
#   .github/scripts/collect-assets.sh <out dir> <tools dir> <tag> <dist dir> <esp dir> <maint dir> <em-web dir> \
#       <otafix dir> <otafix.lock> <gdfu dir> <gdfu.lock>
#
# <esp dir> holds the signed ESP32-S3 files (XIAO ESP32-S3, RAK3112, T-Beam 1W, Station G2, T-Beam
# Supreme, Heltec WiFi LoRa 32, T-Deck companion) the release workflow's esp jobs built, signed and
# checked.
# <maint dir> holds the nRF52840 tool images the build job packaged: per board the maint package
# (*_maint-ota.zip), the wipe package (*_wipe-ota.zip) and the wipe UF2
# (*_WIPE-identity-and-contacts.uf2). They are published only inside embermesh-tools-<tag>.tar.gz,
# as tools/<file>, and listed one by one in manifest.json.
# <otafix dir> holds the OTAFIX bootloader updater packages otafix.sh made from <otafix.lock>; they
# go into the same bundle (tools/<file>), exactly the ones the lock names. So do the GDFU updater
# packages gdfu.sh made from <gdfu.lock> in <gdfu dir>, with GDFU's licence
# (.github/gdfu-LICENSE.txt) as tools/gdfu-LICENSE.txt: the licence of the binaries they hold.
# The published images are named <bin>-<tag><suffix> (heltec_t1_companion-v1.19.0.2-ota.zip), so a
# downloaded file says which release it is from. The files in the two tools bundles, the licences
# and SHA256SUMS keep their names.
# The licences are published next to the images and in the same bundle: ours (LICENSE), those of the
# third-party code in the images (THIRD_PARTY_NOTICES.txt) and Lua's on its own (vendor/lua/LICENSE,
# as LICENSE-lua.txt: Lua is part of the T-Deck companion).
# <em-web dir> holds em-web.tar.gz (the web flasher's wasm package, built by the release workflow's
# em-web job); it goes into the same bundle as tools/em-web.tar.gz.
set -euo pipefail
out="${1:?out dir}" tools="${2:?tools dir}" tag="${3:?tag}" dist="${4:?dist dir}" esp="${5:?esp dir}"
maint="${6:?maint dir}" emweb="${7:?em-web dir}" otafix="${8:?otafix dir}" lock="${9:?otafix.lock}"
gdfu="${10:?gdfu dir}" gdfu_lock="${11:?gdfu.lock}"
here="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
mkdir -p "$dist"

# Puts images into <dist dir> under the names the release publishes.
publish() { # <file>...
  local file name suffix
  for file in "$@"; do
    name="${file##*/}"
    case "$name" in
      *-ota.zip) suffix=-ota.zip ;;
      *-merged.bin) suffix=-merged.bin ;;
      *.uf2 | *.hex | *.elf | *.ota) suffix=".${name##*.}" ;;
      *) echo "collect-assets: $file is not a kind of image a release publishes" >&2; exit 1 ;;
    esac
    install -m 644 "$file" "$dist/${name%"$suffix"}-$tag$suffix"
  done
}

roles=(repeater companion room_server sensor kiss)
# The SenseCAP Solar Node P1, the Heltec T114, the Wio Tracker L1, the WisMesh Tag, the
# ThinkNode M3 and M1 and the T-Echo Lite are untested boards, marked Untested.
for board in xiao_nrf52840 heltec_t1 heltec_t096 lilygo_techo rak4631 seeed_sensecap_solar heltec_t114 \
  seeed_wio_tracker_l1 rak_wismesh_tag elecrow_thinknode_m3 elecrow_thinknode_m1 lilygo_techo_lite; do
  for role in "${roles[@]}"; do
    publish "$out/${board}_${role}.uf2" "$out/${board}_${role}-ota.zip"
  done
done
# The RAK3401 and the Seeed T1000-E have repeater and companion only.
for board in rak3401_1w seeed_t1000e; do
  for role in repeater companion; do
    publish "$out/${board}_${role}.uf2" "$out/${board}_${role}-ota.zip"
  done
done
for role in "${roles[@]}"; do
  for ext in hex elf; do
    publish "$out/xiao_nrf54l15_${role}.$ext"
  done
done

# ESP32-S3: the merged flash image of every role, and the signed OTA package of the roles that
# have one, for the XIAO ESP32-S3, the RAK3112, the LilyGo T-Beam 1W and the B&Q Station G2, the
# LilyGo T-Deck companion (its only role), and the three Heltec WiFi LoRa 32 boards and the LilyGo
# T-Beam Supreme (no uplink images). All but the XIAO, the T-Beam 1W and the T-Deck are
# untested boards. Not the bridge repeaters
# (*_repeater_bridge_*): BRIDGE_RELEASED in xtask/src/table.rs lets them be released, but this
# list does not publish them yet.
for board in xiao_esp32s3 rak3112 lilygo_tbeam_1w station_g2; do
  for role in companion repeater room_server repeater_uplink room_server_uplink sensor kiss observer; do
    publish "$esp/${board}_${role}-merged.bin"
  done
  for role in companion repeater room_server repeater_uplink room_server_uplink observer; do
    publish "$esp/${board}_${role}.ota"
  done
done
# The Heltec WiFi LoRa 32 V3, V4 and V4-R8 and the LilyGo T-Beam Supreme (untested): six roles, no
# uplink images.
for board in heltec_v3 heltec_v4 heltec_v4r8 lilygo_tbeam_supreme; do
  for role in companion repeater room_server sensor kiss observer; do
    publish "$esp/${board}_${role}-merged.bin"
  done
  for role in companion repeater room_server observer; do
    publish "$esp/${board}_${role}.ota"
  done
done
publish "$esp/lilygo_tdeck_companion-merged.bin" "$esp/lilygo_tdeck_companion.ota"
add_licences() { # <dir>
  install -m 644 "$here/../../LICENSE" "$here/../../THIRD_PARTY_NOTICES.txt" "$1/"
  install -m 644 "$here/../../vendor/lua/LICENSE" "$1/LICENSE-lua.txt"
}
add_licences "$dist"

# Only what flashing needs; the paths inside are tools/<file>, as docs/flashing.md runs them.
tar --owner=0 --group=0 --numeric-owner --sort=name --mtime=@0 \
  -C "$tools/.." -czf "$dist/embermesh-nrf54-tools-$tag.tar.gz" \
  "$(basename -- "$tools")/nrf54-backup.sh" "$(basename -- "$tools")/nrf54-common.sh" \
  "$(basename -- "$tools")/nrf54-flash.sh" "$(basename -- "$tools")/nrf54-recover.sh" \
  "$(basename -- "$tools")/elf-guard.py" "$(basename -- "$tools")/words2bin.py"

# The nRF52 tool images (maint, wipe), the OTAFIX and GDFU updaters and em-web, in their own bundle
# (the only place a *_maint, *_wipe or *_WIPE file, a bootloader updater or em-web.tar.gz is
# published).
stage="$(mktemp -d)"
trap 'rm -rf -- "$stage"' EXIT
mkdir "$stage/tools"
maint_files=()
# The RAK4631's, the T1000-E's, the SenseCAP Solar Node's, the T114's, the Wio Tracker L1's, the
# WisMesh Tag's, the ThinkNode M3's and M1's and the T-Echo Lite's too: the web flasher's nRF52
# backup runs the maint image.
for board in xiao_nrf52840 heltec_t1 heltec_t096 lilygo_techo rak3401_1w rak4631 seeed_t1000e \
  seeed_sensecap_solar heltec_t114 seeed_wio_tracker_l1 rak_wismesh_tag elecrow_thinknode_m3 \
  elecrow_thinknode_m1 lilygo_techo_lite; do
  for f in "${board}_maint-ota.zip" "${board}_wipe-ota.zip" "${board}_WIPE-identity-and-contacts.uf2"; do
    install -m 644 "$maint/$f" "$stage/tools/"
    maint_files+=("tools/$f")
  done
done
# The bootloader updaters: each lock decides which (an extra or a missing file is an error).
add_updaters() { # <name> <dir> <lock> <lock checker>
  local name="$1" dir="$2" lockfile="$3" checker="$4" have want f names
  mapfile -t names < <(python3 -I "$here/$checker" --names "$lockfile")
  [ "${#names[@]}" -gt 0 ] || { echo "collect-assets: no $name packages in $lockfile" >&2; exit 1; }
  have="$(find "$dir" -mindepth 1 -printf '%P\n' | LC_ALL=C sort)"
  want="$(printf '%s\n' "${names[@]}" | LC_ALL=C sort)"
  if [ "$have" != "$want" ]; then
    echo "collect-assets: $dir must hold exactly the $name packages $lockfile names; it has: $have" >&2
    exit 1
  fi
  for f in "${names[@]}"; do
    install -m 644 "$dir/$f" "$stage/tools/"
    maint_files+=("tools/$f")
  done
}
add_updaters OTAFIX "$otafix" "$lock" otafix_lock.py
add_updaters GDFU "$gdfu" "$gdfu_lock" gdfu_lock.py
install -m 644 "$here/../gdfu-LICENSE.txt" "$stage/tools/gdfu-LICENSE.txt"
maint_files+=("tools/gdfu-LICENSE.txt")
add_licences "$stage/tools"
maint_files+=("tools/LICENSE" "tools/THIRD_PARTY_NOTICES.txt" "tools/LICENSE-lua.txt")
# The web flasher's wasm package (em-web/pkg, packed by the em-web job).
install -m 644 "$emweb/em-web.tar.gz" "$stage/tools/"
maint_files+=("tools/em-web.tar.gz")
tar --owner=0 --group=0 --numeric-owner --sort=name --mtime=@0 \
  -C "$stage" -czf "$dist/embermesh-tools-$tag.tar.gz" "${maint_files[@]}"

# Checksums last, over everything above.
# find leaves SHA256SUMS itself out.
# shellcheck disable=SC2094
(cd "$dist" && find . -type f ! -name SHA256SUMS -printf '%P\n' | LC_ALL=C sort | xargs -d '\n' sha256sum > SHA256SUMS)
