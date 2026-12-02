#!/usr/bin/env bash
# coex-spike: THROWAWAY RESEARCH SPIKE. Builds the XIAO ESP32-S3 companion with BLE and the
# observer's WiFi/MQTT uplink running together (fw-esp feature `coex-spike`, see
# fw-esp/src/spike.rs). A dev image (no OTA key): never flash it to a node the user uses.
#
#   coex-spike.sh [--dev-stats]
#
# The PSRAM is always the first heap region (feature `psram`, part of `wifi`, which `coex-spike`
# turns on). --dev-stats adds the 60 s dev-stats line. Writes fw-esp/out/xiao_esp32s3_companion_coex_spike*.elf
# (and .bin, the app image xtask would flash) and prints the section sizes. Flash it with
#
#   cargo xtask flash xiaos3 --image fw-esp/out/<that>.elf --serial <MAC>
#
# Builds in fw-esp/target/coex-spike, so the xtask images are left alone.
# Run as: bash --noprofile --norc fw-esp/tools/coex-spike.sh ...
set -euo pipefail

die() {
    printf 'coex-spike.sh: %s\n' "$*" >&2
    exit 1
}

stats=0
for a in "$@"; do
    case "$a" in
        --dev-stats) stats=1 ;;
        *) die "unknown option $a (usage: coex-spike.sh [--dev-stats])" ;;
    esac
done

here="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
fw="$(cd -- "$here/.." && pwd)"
target="$fw/target/coex-spike"
out="$fw/out"

feats="esp32s3,ota,verbose-logs,stack-logs,coex-spike"
stem="xiao_esp32s3_companion_coex_spike"
if [ "$stats" -eq 1 ]; then
    feats="$feats,dev-stats"
    stem="${stem}_stats"
fi

# shellcheck disable=SC1091
. "$HOME/export-esp.sh"
# A dev image: never with the release (or any) OTA key.
unset EM_OTA_PUBKEY
(
    cd -- "$fw"
    CARGO_TARGET_DIR="$target" cargo build --locked --release \
        --bin xiao_esp32s3_companion --no-default-features --features "$feats"
)
elf="$target/xtensa-esp32s3-none-elf/release/xiao_esp32s3_companion"
mkdir -p -- "$out"
cp -- "$elf" "$out/$stem.elf"
espflash save-image --chip esp32s3 --flash-size 8mb \
    --partition-table "$fw/partitions/xiao_esp32s3.csv" "$elf" "$out/$stem.bin" >/dev/null
printf 'features: %s\n' "$feats"
printf 'app image: %s (%s bytes)\n' "$out/$stem.bin" "$(stat -c %s -- "$out/$stem.bin")"
xtensa-esp32s3-elf-size -A "$out/$stem.elf" |
    awk '$1 ~ /^\.(rwtext|rwtext\.wifi|rwdata_dummy|data|data\.wifi|bss|stack|dram2_uninit|vectors)$/'
printf 'flash with: cargo xtask flash xiaos3 --image %s --serial <MAC>\n' "$out/$stem.elf"
