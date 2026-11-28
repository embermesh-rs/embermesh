#!/usr/bin/env bash
# Pick the files a release publishes from build-uf2.sh's output directory, and put them (and the
# nRF54 tools) in a directory. An explicit list, no globs: a missing image is an error, and a
# debug-only image (bring-up, p256_selftest, -dev) can never be published by accident.
#
#   .github/scripts/collect-assets.sh <out dir> <tools dir> <tag> <dist dir>
set -euo pipefail
out="${1:?out dir}" tools="${2:?tools dir}" tag="${3:?tag}" dist="${4:?dist dir}"
mkdir -p "$dist"

roles=(repeater companion room_server sensor kiss)
for board in xiao_nrf52840 heltec_t1 lilygo_techo; do
  for role in "${roles[@]}"; do
    install -m 644 "$out/${board}_${role}.uf2" "$dist/"
  done
done
for role in repeater companion; do
  install -m 644 "$out/rak3401_1w_${role}.uf2" "$dist/"
done
for role in "${roles[@]}"; do
  for ext in hex elf; do
    install -m 644 "$out/xiao_nrf54l15_${role}.$ext" "$dist/"
  done
done

# Only what flashing needs; the paths inside are tools/<file>, as docs/flashing.md runs them.
tar --owner=0 --group=0 --numeric-owner --sort=name --mtime=@0 \
  -C "$tools/.." -czf "$dist/embermesh-nrf54-tools-$tag.tar.gz" \
  "$(basename -- "$tools")/nrf54-backup.sh" "$(basename -- "$tools")/nrf54-common.sh" \
  "$(basename -- "$tools")/nrf54-flash.sh" "$(basename -- "$tools")/nrf54-recover.sh" \
  "$(basename -- "$tools")/elf-guard.py" "$(basename -- "$tools")/words2bin.py"

# Checksums last, over everything above.
(cd "$dist" && find . -type f ! -name SHA256SUMS -printf '%P\n' | LC_ALL=C sort | xargs -d '\n' sha256sum > SHA256SUMS)
