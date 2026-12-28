#!/usr/bin/env bash
# Put one board's test-build files into a directory, under names that carry the commit and not a
# version: <bin>-<hash><suffix> (.github/workflows/test-build.yml). With them: SHA256SUMS, the
# licences and BUILD.txt. A missing image is an error. The ESP32-S3 .ota packages are left out: they
# are unsigned here, and a node refuses them.
#
#   COMMIT=<sha> LIBRARY=<sha> VERSION=<a.b.c.d> SOURCE_DATE_EPOCH=<s> \
#     .github/scripts/collect-test-build.sh <repository dir> <dist dir> <boards.json> <board> <hash> <bin>...
set -euo pipefail
repo="${1:?repository dir}" dist="${2:?dist dir}" boards="${3:?boards.json}" board="${4:?board}" hash="${5:?hash}"
shift 5
[ "$#" -gt 0 ] || { echo "::error::collect-test-build: no image named" >&2; exit 1; }
: "${COMMIT:?}" "${LIBRARY:?}" "${VERSION:?}" "${SOURCE_DATE_EPOCH:?}"

row="$(jq -er --arg b "$board" '.boards[] | select(.name == $b) | [.chip, .status, .alias, .title] | @tsv' "$boards")" ||
  { echo "::error::collect-test-build: no board $board in $boards" >&2; exit 1; }
IFS=$'\t' read -r chip status alias title <<< "$row"
case "$chip" in
  nrf52840) out="$repo/fw-nrf/out" suffixes=(.uf2 -ota.zip) ;;
  nrf54l15) out="$repo/fw-nrf/out" suffixes=(.hex .elf) ;;
  esp32s3) out="$repo/fw-esp/out" suffixes=(-merged.bin) ;;
  *) echo "::error::collect-test-build: unknown chip $chip" >&2; exit 1 ;;
esac

mkdir -p "$dist"
for bin in "$@"; do
  for suffix in "${suffixes[@]}"; do
    install -m 644 "$out/$bin$suffix" "$dist/$bin-$hash$suffix"
  done
done
# A commit from before 24 December 2026 has no notices: then those of the workflow's
# own commit. (The sparse checkout of the workflow has the files of the top folder.)
notices="$repo/THIRD_PARTY_NOTICES.txt"
[ -f "$notices" ] || notices="$(dirname -- "${BASH_SOURCE[0]}")/../../THIRD_PARTY_NOTICES.txt"
install -m 644 "$repo/LICENSE" "$notices" "$dist/"
# A commit from before the Lua apps has no Lua in its images.
if [ -f "$repo/vendor/lua/LICENSE" ]; then
  install -m 644 "$repo/vendor/lua/LICENSE" "$dist/LICENSE-lua.txt"
fi

{
  cat <<TEXT
EmberMesh: Test build, not a release.

Board:            $title ($board)
Firmware version: v$VERSION
embermesh:        $COMMIT
ember-meshcore:   $LIBRARY
Commit date:      $(date -u -d "@$SOURCE_DATE_EPOCH" +%Y-%m-%dT%H:%M:%SZ)

The node itself reports the plain version (v$VERSION), not the commit: note which file you flashed.
TEXT
  if [ "$status" = untested ]; then
    printf '\nThis board is untested: not tested on hardware, or not soaked yet. Expect bugs.\n'
  fi
  case "$chip" in
    nrf52840) file="the .uf2 of your role" ;;
    nrf54l15) file="the .hex of your role" ;;
    esp32s3) file="the -merged.bin of your role" ;;
  esac
  cat <<TEXT

Flash with the web flasher (desktop Chrome or Edge):
  1. Open https://flasher.embermesh.dev, choose your board and Connect.
  2. Save a backup of the node.
  3. On the Install tab, open "Install my own EmberMesh build", choose "Use a file from my
     computer" and choose $file.
The page calls the file unverified, because it is not in a signed release.

TEXT
  case "$chip" in
    nrf52840)
      echo "Or, if the node has an OTAFIX or another Bluetooth bootloader (not GDFU, which takes no update"
      echo "from a phone), send the -ota.zip with the nRF Device Firmware Update app."
      ;;
    nrf54l15)
      echo "Or, from a checkout, flash over SWD: cargo xtask flash $alias --image <file>.elf"
      ;;
    esp32s3)
      echo "There is no .ota file. Go back to a release over USB, or, for a role whose release has an .ota"
      echo "file (not sensor and kiss), with that signed update."
      ;;
  esac
  echo "How: https://github.com/${GITHUB_REPOSITORY:-embermesh-rs/embermesh}/blob/$COMMIT/docs/flashing.md"
} > "$dist/BUILD.txt"

# find leaves SHA256SUMS itself out.
# shellcheck disable=SC2094
(cd "$dist" && find . -type f ! -name SHA256SUMS -printf '%P\n' | LC_ALL=C sort | xargs -d '\n' sha256sum > SHA256SUMS)
