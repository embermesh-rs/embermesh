#!/usr/bin/env bash
# Back up the nRF54L15 RRAM windows over SWD, read-only.
#
#   nrf54-backup.sh <outdir>
#
# Writes lfs.bin (0x14E000, 23 blocks), bond.bin (0x14A000, 16 KiB), full.bin (0x0-0x165000),
# board.txt (board xiao-nrf54l15, the format `cargo xtask backup` writes, so a backup made for
# this board cannot later be restored onto another) and a .crc manifest (SHA-256, size, name). Each region is read twice and the two CRC32s must match.
# The backups hold the node's private key (_main.id) and BLE LTKs: files are mode 600, the
# directory mode 700, and the directory must not be in a git work tree unless git ignores it.
# If git is missing the tool refuses, unless NRF54_ALLOW_NO_GIT=1. On any failure the key-bearing
# files of an unfinished backup (no .crc) are removed. Run it as
#   bash --noprofile --norc nrf54-backup.sh <outdir>
set -euo pipefail
umask 077
# shellcheck source=nrf54-common.sh
. "$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)/nrf54-common.sh"

[ "$#" -eq 1 ] || die "usage: nrf54-backup.sh <outdir>"
out="$1"
case "$out" in -*) die "outdir must not start with '-'" ;; esac

# name address words
regions=(
    "lfs.bin 0x14E000 23552"
    "bond.bin 0x14A000 4096"
    "full.bin 0x0 365568"
)

tmp=""
created=0
cleanup() {
    [ -z "$tmp" ] || rm -rf -- "$tmp"
    if [ "$created" -eq 1 ] && [ ! -e "$out/.crc" ]; then
        rm -f -- "$out/lfs.bin" "$out/bond.bin" "$out/full.bin" "$out/board.txt"
    fi
}
trap cleanup EXIT

check_probe
if [ -e "$out" ]; then
    [ -d "$out" ] || die "$out exists and is not a directory"
    [ -z "$(ls -A -- "$out")" ] || die "$out is not empty; refusing to mix backups"
fi
mkdir -p -m 700 -- "$out"
chmod 700 -- "$out"
created=1
if command -v git >/dev/null 2>&1; then
    if git -C "$out" rev-parse --is-inside-work-tree >/dev/null 2>&1 &&
        ! git -C "$out" check-ignore -q -- "$out/lfs.bin"; then
        die "$out is inside a git work tree and not ignored: backups hold private keys"
    fi
elif [ "${NRF54_ALLOW_NO_GIT:-}" != 1 ]; then
    die "git not found, cannot tell whether $out is tracked (NRF54_ALLOW_NO_GIT=1 to override)"
fi

"$PROBE_RS" read --help >/dev/null 2>&1 || die "this probe-rs has no 'read' subcommand"

tmp="$(mktemp -d -- "$out/.tmp.XXXXXX")"

for r in "${regions[@]}"; do
    read -r name addr words <<<"$r"
    echo "reading $name ($words words at $addr), twice" >&2
    crc_a="$(dump_region "$addr" "$words" "$tmp/$name")"
    crc_b="$(dump_region "$addr" "$words" "$tmp/$name.2")"
    [ "$crc_a" = "$crc_b" ] || die "$name: two reads differ ($crc_a vs $crc_b)"
    rm -f -- "$tmp/$name.2"
    chmod 600 -- "$tmp/$name"
done

for r in "${regions[@]}"; do
    read -r name _ _ <<<"$r"
    mv -- "$tmp/$name" "$out/$name"
done
# board.txt: the same four lines `cargo xtask backup` writes for this board. The default probe
# of this script is the xiao-nrf54l15; use `cargo xtask` for any other nRF54L15 board.
printf 'format=1\nboard=xiao-nrf54l15\nchip=nRF54L15\nsource=nrf54-backup.sh\n' >"$out/board.txt"
chmod 600 -- "$out/board.txt"
# The manifest goes in last: a partial backup has no .crc and the recover tool refuses it.
py "$TOOLS_DIR/words2bin.py" --make-manifest "$out" lfs.bin bond.bin full.bin board.txt
py "$TOOLS_DIR/words2bin.py" --verify-manifest "$out" || die "manifest does not verify"
echo "backup ok: $out" >&2
