#!/usr/bin/env bash
# Fetch the pinned OTAFIX bootloader updaters, check them and repackage each as a legacy DFU
# bootloader package.
#
#   .github/scripts/otafix.sh <otafix.lock> <out dir> <xtask binary>
#
# For every entry of the lock (format: .github/scripts/otafix_lock.py) it downloads the upstream
# update-*_nosd.uf2 asset, refuses it unless its size and sha256 are the pinned ones, and runs
# `xtask otafix-pack`, which validates the UF2 and checks that the bootloader image says the pinned
# version, Board-ID and SoftDevice (the board's own), then writes
# <out dir>/<file>_update-otafix-<version>.zip. Runs no code from the download: it is data only.
# No secret and no cargo: <xtask binary> is a built xtask. <out dir> must be new or empty of
# these packages; an existing one is never overwritten.
set -euo pipefail

lock="${1:?otafix.lock}" out="${2:?out dir}" xtask="${3:?xtask binary}"
here="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
[ -x "$xtask" ] || { echo "otafix: $xtask is not an executable" >&2; exit 1; }

# The checked entries, tab separated; a lock that does not validate stops here.
entries="$(python3 -I "$here/otafix_lock.py" "$lock")"
[ -n "$entries" ] || { echo "otafix: no entries in $lock" >&2; exit 1; }

mkdir -p -- "$out"
work="$(mktemp -d)"
trap 'rm -rf -- "$work"' EXIT

count=0
while IFS=$'\t' read -r file board board_id softdevice version url sha size package; do
  dl="$work/$file.uf2"
  echo "otafix: $file ($board, $board_id, $softdevice, $version)"
  curl --fail --silent --show-error --location \
    --proto '=https' --proto-redir '=https' --tlsv1.2 \
    --max-filesize "$size" --max-time 120 --retry 3 \
    --output "$dl" -- "$url"
  actual_size="$(stat -c %s -- "$dl")"
  if [ "$actual_size" != "$size" ]; then
    echo "otafix: $file: downloaded $actual_size bytes, the lock pins $size" >&2
    exit 1
  fi
  printf '%s  %s\n' "$sha" "$dl" | sha256sum --check --strict --status || {
    echo "otafix: $file: sha256 is not the pinned $sha" >&2
    exit 1
  }
  "$xtask" otafix-pack --board "$board" --uf2 "$dl" --out "$out/$package" \
    --version "$version" --board-id "$board_id" --softdevice "$softdevice"
  count=$((count + 1))
done <<< "$entries"

echo "otafix: $count packages in $out"
