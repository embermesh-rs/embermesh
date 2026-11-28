#!/usr/bin/env bash
# Recover an nRF54L15 from a verified backup (P7-DESIGN I10, tests H1 and H9).
#
#   nrf54-recover.sh --backup <dir> [--restore-full | --stock-hex]
#
# Everything is checked before the board is touched: the backup files are copied into a private
# temp dir, <dir>/.crc (SHA-256, exact window sizes) is verified on the copies, and the stock
# image is guarded. Then only the copies are used: 1. erase all (CTRL-AP ERASEALL: this wipes
# everything, identity included, which is why the backup comes first); 2. the optional stock
# image: --stock-hex (stock.hex, which must be listed in the manifest and stay below the bond
# store) or --restore-full (full.bin, exactly 0x165000 bytes); the two are exclusive; 3. lfs.bin
# at 0x14E000, last, so nothing else can overwrite it; 4. /lfs is read back and compared with
# lfs.bin; 5. reset. UICR is never written. PROBE_RS other than probe-rs is refused unless
# NRF54_TEST=1. Run as
#   bash --noprofile --norc nrf54-recover.sh --backup <dir>
set -euo pipefail
umask 077
requested_probe_rs="${PROBE_RS:-}"
# shellcheck source=nrf54-common.sh
. "$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)/nrf54-common.sh"
if [ -n "$requested_probe_rs" ] && [ "$requested_probe_rs" != probe-rs ] &&
    [ "${NRF54_TEST:-}" != 1 ]; then
    die "refusing a non-default PROBE_RS"
fi

readonly LFS_ADDR=0x14E000
readonly LFS_WORDS=23552
readonly USAGE="usage: nrf54-recover.sh --backup <dir> [--restore-full | --stock-hex]"

dir=""
full=0
hex=0
while [ "$#" -gt 0 ]; do
    case "$1" in
    --backup)
        [ "$#" -ge 2 ] || die "--backup needs a directory"
        dir="$2"
        shift 2
        ;;
    --restore-full)
        full=1
        shift
        ;;
    --stock-hex)
        hex=1
        shift
        ;;
    *) die "$USAGE" ;;
    esac
done
[ -n "$dir" ] || die "$USAGE"
[ "$full" -eq 0 ] || [ "$hex" -eq 0 ] || die "--restore-full and --stock-hex are exclusive"
case "$dir" in -*) die "directory must not start with '-'" ;; esac
[ -d "$dir" ] || die "$dir: not a directory"

tmp="$(mktemp -d)"
trap 'rm -rf -- "$tmp"' EXIT

# Work on private copies from here on: what is verified is what is flashed.
for f in .crc lfs.bin bond.bin full.bin stock.hex; do
    if [ -L "$dir/$f" ]; then die "$dir/$f is a symlink; refusing"; fi
    if [ -e "$dir/$f" ]; then
        [ -f "$dir/$f" ] || die "$dir/$f is not a regular file"
        cp -- "$dir/$f" "$tmp/$f"
    fi
done
# The gate: nothing touches the board before every check below passes.
py "$TOOLS_DIR/words2bin.py" --verify-manifest "$tmp" || die "backup does not verify; refusing"
listed() { awk -v n="$1" '$3 == n { found = 1 } END { exit !found }' "$tmp/.crc"; }
if [ "$full" -eq 1 ]; then
    listed full.bin || die "--restore-full: full.bin is not in the manifest"
fi
if [ "$hex" -eq 1 ]; then
    listed stock.hex || die "--stock-hex: stock.hex is not in the manifest"
    py "$TOOLS_DIR/elf-guard.py" --hex "$tmp/stock.hex" || die "elf-guard refused stock.hex"
fi

check_probe
probe erase --allow-erase-all
if [ "$hex" -eq 1 ]; then
    probe download --binary-format hex --verify "$tmp/stock.hex"
elif [ "$full" -eq 1 ]; then
    probe download --binary-format bin --base-address 0x0 --verify "$tmp/full.bin"
else
    echo "no stock image restored (no --stock-hex, no --restore-full): flash one before booting" >&2
fi
probe download --binary-format bin --base-address "$LFS_ADDR" --verify "$tmp/lfs.bin"

dump_region "$LFS_ADDR" "$LFS_WORDS" "$tmp/lfs.check" >/dev/null
cmp -s -- "$tmp/lfs.check" "$tmp/lfs.bin" || die "/lfs readback differs from the backup"
probe reset
echo "recover ok: /lfs restored and verified" >&2
