#!/usr/bin/env bash
# Fetch the pinned GDFU bootloader updaters, check them and repackage each as a legacy DFU
# bootloader package.
#
#   .github/scripts/gdfu.sh <gdfu.lock> <out dir> <xtask binary>
#
# As otafix.sh: for every entry of the lock (format: .github/scripts/gdfu_lock.py) it downloads the
# upstream update-*_nosd.uf2 asset, refuses it unless its size and sha256 are the pinned ones, and
# runs `xtask gdfu-pack`, which validates the UF2 and checks that the bootloader image says the
# pinned version and Board-ID and carries exactly the radio marker of the entry's board and band,
# then writes <out dir>/<file>_<band>_update-<version>.zip. Runs no code from the download: it is
# data only. No secret and no cargo: <xtask binary> is a built xtask. <out dir> must be new or
# empty of these packages; an existing one is never overwritten.
set -euo pipefail

lock="${1:?gdfu.lock}" out="${2:?out dir}" xtask="${3:?xtask binary}"
here="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
[ -x "$xtask" ] || { echo "gdfu: $xtask is not an executable" >&2; exit 1; }

# The checked entries, tab separated; a lock that does not validate stops here.
entries="$(python3 -I "$here/gdfu_lock.py" "$lock")"
[ -n "$entries" ] || { echo "gdfu: no entries in $lock" >&2; exit 1; }

mkdir -p -- "$out"
work="$(mktemp -d)"
trap 'rm -rf -- "$work"' EXIT

count=0
while IFS=$'\t' read -r file board board_id softdevice band gdfu_board version url sha size package; do
  dl="$work/${file}_$band.uf2"
  echo "gdfu: $file $band ($board, $board_id, $softdevice, $version)"
  curl --fail --silent --show-error --location \
    --proto '=https' --proto-redir '=https' --tlsv1.2 \
    --max-filesize "$size" --max-time 120 --retry 3 \
    --output "$dl" -- "$url"
  actual_size="$(stat -c %s -- "$dl")"
  if [ "$actual_size" != "$size" ]; then
    echo "gdfu: $file $band: downloaded $actual_size bytes, the lock pins $size" >&2
    exit 1
  fi
  printf '%s  %s\n' "$sha" "$dl" | sha256sum --check --strict --status || {
    echo "gdfu: $file $band: sha256 is not the pinned $sha" >&2
    exit 1
  }
  "$xtask" gdfu-pack --board "$board" --uf2 "$dl" --out "$out/$package" \
    --version "$version" --board-id "$board_id" --softdevice "$softdevice" \
    --gdfu-board "$gdfu_board" --band "$band"
  count=$((count + 1))
done <<< "$entries"

echo "gdfu: $count packages in $out"
