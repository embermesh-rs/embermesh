#!/usr/bin/env bash
# Pick the files a release publishes from the xtask output (fw-nrf/out), and put them (and the
# nRF54 tools) in a directory. An explicit list, no globs: a missing image is an error, and a
# debug-only image (bring-up, p256_selftest, -dev) can never be published by accident.
#
#   .github/scripts/collect-assets.sh <out dir> <tools dir> <tag> <dist dir> <esp dir> <maint dir> <em-web dir>
#
# <esp dir> holds the signed XIAO ESP32-S3 files the release workflow's esp job built and checked.
# <maint dir> holds the nRF52840 maint tool packages (*_maint-ota.zip); they are published only
# inside embermesh-tools-<tag>.tar.gz, as tools/<file>, and listed one by one in manifest.json.
# <em-web dir> holds em-web.tar.gz (the web flasher's wasm package, built by the release workflow's
# em-web job); it goes into the same bundle as tools/em-web.tar.gz.
set -euo pipefail
out="${1:?out dir}" tools="${2:?tools dir}" tag="${3:?tag}" dist="${4:?dist dir}" esp="${5:?esp dir}"
maint="${6:?maint dir}" emweb="${7:?em-web dir}"
mkdir -p "$dist"

roles=(repeater companion room_server sensor kiss)
for board in xiao_nrf52840 heltec_t1 lilygo_techo; do
  for role in "${roles[@]}"; do
    install -m 644 "$out/${board}_${role}.uf2" "$out/${board}_${role}-ota.zip" "$dist/"
  done
done
for role in repeater companion; do
  install -m 644 "$out/rak3401_1w_${role}.uf2" "$out/rak3401_1w_${role}-ota.zip" "$dist/"
done
for role in "${roles[@]}"; do
  for ext in hex elf; do
    install -m 644 "$out/xiao_nrf54l15_${role}.$ext" "$dist/"
  done
done

# XIAO ESP32-S3: the merged flash image of every role, and the signed OTA package of the roles that
# have one. Not the RAK3112 (rak3112_*, dev and test only) and not the bridge repeaters
# (*_repeater_bridge_*, unreleased: BRIDGE_RELEASED in xtask/src/table.rs).
for role in companion repeater room_server repeater_uplink room_server_uplink sensor kiss observer; do
  install -m 644 "$esp/xiao_esp32s3_${role}-merged.bin" "$dist/"
done
for role in companion repeater room_server repeater_uplink room_server_uplink observer; do
  install -m 644 "$esp/xiao_esp32s3_${role}.ota" "$dist/"
done

# Only what flashing needs; the paths inside are tools/<file>, as docs/flashing.md runs them.
tar --owner=0 --group=0 --numeric-owner --sort=name --mtime=@0 \
  -C "$tools/.." -czf "$dist/embermesh-nrf54-tools-$tag.tar.gz" \
  "$(basename -- "$tools")/nrf54-backup.sh" "$(basename -- "$tools")/nrf54-common.sh" \
  "$(basename -- "$tools")/nrf54-flash.sh" "$(basename -- "$tools")/nrf54-recover.sh" \
  "$(basename -- "$tools")/elf-guard.py" "$(basename -- "$tools")/words2bin.py"

# The nRF52 maint tool images and em-web, in their own bundle (the only place a *_maint file or
# em-web.tar.gz is published).
stage="$(mktemp -d)"
trap 'rm -rf -- "$stage"' EXIT
mkdir "$stage/tools"
maint_files=()
for board in xiao_nrf52840 heltec_t1 lilygo_techo rak3401_1w; do
  install -m 644 "$maint/${board}_maint-ota.zip" "$stage/tools/"
  maint_files+=("tools/${board}_maint-ota.zip")
done
# The web flasher's wasm package (em-web/pkg, packed by the em-web job).
install -m 644 "$emweb/em-web.tar.gz" "$stage/tools/"
maint_files+=("tools/em-web.tar.gz")
tar --owner=0 --group=0 --numeric-owner --sort=name --mtime=@0 \
  -C "$stage" -czf "$dist/embermesh-tools-$tag.tar.gz" "${maint_files[@]}"

# Checksums last, over everything above.
(cd "$dist" && find . -type f ! -name SHA256SUMS -printf '%P\n' | LC_ALL=C sort | xargs -d '\n' sha256sum > SHA256SUMS)
