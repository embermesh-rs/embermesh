#!/usr/bin/env bash
# Flash an nRF54L15 ELF over SWD.
#
#   nrf54-flash.sh <elf>
#
# 1. the ELF is copied to a private temp file and elf-guard.py checks the copy (app window
# only, never UICR); 2. exactly one pinned probe; 3. the copy is downloaded with readback verify,
# sector erase only (the whole-chip erase option is never used: it would wipe /lfs); 4. clear
# the leftover boot marker, `POWER.GPREGRET[1]` and its copy in the retained RAM (the fourth word
# of the block right below the main stack, for each stack size of the images: 24 KiB, 25 KiB (the
# companion's -dev image) and 27 KiB (the companion), as MARKER_ADDRS in
# xtask/src/backup/nrf54.rs; the three clock words stay, so the clock carries across a reflash with
# an image of the same stack size),
# by RAM and POWER register writes only, never UICR; 5. reset;
# 6. an attach check after NRF54_ATTACH_WAIT_S seconds (default 60). Run as
#   bash --noprofile --norc nrf54-flash.sh <elf>
set -euo pipefail
umask 077
# shellcheck source=nrf54-common.sh
. "$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)/nrf54-common.sh"

[ "$#" -eq 1 ] || die "usage: nrf54-flash.sh <elf>"
elf="$1"
case "$elf" in -*) die "file name must not start with '-'" ;; esac
[ -f "$elf" ] || die "$elf: no such file"
wait_s="${NRF54_ATTACH_WAIT_S:-60}"
case "$wait_s" in
'' | *[!0-9]*) die "NRF54_ATTACH_WAIT_S must be a number of seconds" ;;
esac

# Guard and flash the same bytes: a copy nobody else can replace between the two.
tmp="$(mktemp -d)"
trap 'rm -rf -- "$tmp"' EXIT
cp -- "$elf" "$tmp/image.elf"
py "$TOOLS_DIR/elf-guard.py" "$tmp/image.elf" || die "elf-guard refused $elf"
check_probe
probe download --verify "$tmp/image.elf"
# POWER.GPREGRET[1] (POWER_S 0x5010E000 + 0x504) and the marker word of `.em_retained`.
probe write b32 0x5010E504 0
probe write b32 0x20039FEC 0
probe write b32 0x20039BEC 0
probe write b32 0x200393EC 0
probe reset
sleep "$wait_s"
probe read b32 0x0 1 >/dev/null ||
    die "flashed, but the target cannot be attached after ${wait_s}s (SWD unreachable in idle)"
echo "flash ok, attach ok after ${wait_s}s" >&2
