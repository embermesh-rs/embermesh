#!/usr/bin/env bash
# coex-spike: THROWAWAY RESEARCH SPIKE. Builds the XIAO ESP32-S3 companion with BLE and the
# observer's WiFi/MQTT uplink running together (fw-esp feature `coex-spike`, see
# fw-esp/src/spike.rs). A dev image (no OTA key): never flash it to a node the user uses.
#
#   coex-spike.sh [--dev-stats] [--release-like] [--slim]
#                 [--tls-min] [--tls-opt=LEVEL] [--sta-ota] [--crypto-opt=LEVEL]
#                 [--radio-opt=LEVEL]
#
# Default: verbose logs and the BLE host's logs (the original spike build); --dev-stats adds the
# 60 s dev-stats line. The PSRAM is always the first heap region (feature `psram`, part of
# `wifi-station`, which `coex-spike` turns on).
#
# Size work (each option alone measures one cut; --slim is the combination):
#   --release-like     quiet-logs instead of verbose-logs, no stack-logs (as the plain companion).
#   --tls-min          MbedTLS built from source with only what the uplink needs (feature
#                      `coex-spike-tls-min`; the default is the prebuilt `tls` profile).
#   --tls-opt=L        GCC level for that MbedTLS build: O2 (default), O3 or Os. MbedTLS's CMake
#                      build is MinSizeRel (-Os), which made the TLS handshake slower than the
#                      prebuilt library (Espressif clang); O2 costs about 17 KiB of flash, O3
#                      about 46 KiB. Applied with tools/coex-spike-mbedtls-opt.h (see there).
#   --sta-ota          no OTA hotspot: `start ota` opens the upload page on the WiFi station's
#                      address, as on the observer (feature `coex-spike-sta-ota`), with a lower
#                      upload rate floor (4 KiB/s instead of 20 KiB/s).
#   --crypto-opt=L     opt-level L (3, 2, s, z) for the RustCrypto LESC/mesh crates (p256,
#                      crypto-bigint, primeorder, primefield, elliptic-curve, sha2, aes); default
#                      3 as in Cargo.toml. Changes the BLE pairing time: measure it on hardware.
#   --radio-opt=L      opt-level L for esp-radio (default 3; the esp-radio docs require 2 or 3).
#   --slim             --release-like --tls-min --sta-ota (the opt-levels stay at their defaults
#                      unless given: they are pending the hardware pairing timing).
#
# Writes fw-esp/out/xiao_esp32s3_companion_coex_spike*.elf (and .bin, the app image xtask would
# flash; the .bin must fit the smaller OTA slot, ota_1, 1776 KiB) and prints the section sizes.
# Flash it with
#
#   cargo xtask flash xiaos3 --image fw-esp/out/<that>.elf --serial <MAC>
#
# Builds in fw-esp/target/coex-spike (fw-esp/target/coex-spike-tlsmin-<LEVEL> for --tls-min,
# whose MbedTLS is compiled from C), so the xtask images are left alone.
# Run as: bash --noprofile --norc fw-esp/tools/coex-spike.sh ...
set -euo pipefail

usage="usage: coex-spike.sh [--dev-stats] [--release-like] [--slim] [--tls-min] \
[--tls-opt=LEVEL] [--sta-ota] [--crypto-opt=LEVEL] [--radio-opt=LEVEL]"

die() {
    printf 'coex-spike.sh: %s\n' "$*" >&2
    exit 1
}

# An opt-level as a TOML value for `cargo --config` (`s` and `z` are strings).
opt_value() {
    case "$1" in
        0 | 1 | 2 | 3) printf '%s' "$1" ;;
        s | z) printf '"%s"' "$1" ;;
        *) die "bad opt-level $1 (0, 1, 2, 3, s or z)" ;;
    esac
}

stats=0
release=0
tls_min=0
tls_opt=O2
sta_ota=0
crypto_opt=""
radio_opt=""
for a in "$@"; do
    case "$a" in
        --dev-stats) stats=1 ;;
        --release-like) release=1 ;;
        --tls-min) tls_min=1 ;;
        --tls-opt=*) tls_opt="${a#*=}" ;;
        --sta-ota) sta_ota=1 ;;
        --crypto-opt=*) crypto_opt="${a#*=}" ;;
        --radio-opt=*) radio_opt="${a#*=}" ;;
        --slim)
            release=1
            tls_min=1
            sta_ota=1
            ;;
        *) die "unknown option $a ($usage)" ;;
    esac
done

here="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
fw="$(cd -- "$here/.." && pwd)"
target="$fw/target/coex-spike"
out="$fw/out"

stem="xiao_esp32s3_companion_coex_spike"
if [ "$release" -eq 1 ]; then
    feats="esp32s3,ota,quiet-logs,coex-spike"
    stem="${stem}_rel"
else
    feats="esp32s3,ota,verbose-logs,stack-logs,coex-spike"
fi
if [ "$stats" -eq 1 ]; then
    feats="$feats,dev-stats"
    stem="${stem}_stats"
fi
case "$tls_opt" in
    Os | O2 | O3) ;;
    *) die "bad --tls-opt $tls_opt (Os, O2 or O3)" ;;
esac
# The C flags of the from-source MbedTLS build: fw-esp/.cargo/config.toml's
# CFLAGS_xtensa_esp32s3_none_elf (an environment variable takes precedence over it), plus the
# forced include that sets MbedTLS's optimisation level (the cmake crate drops -O flags).
tls_cflags=""
if [ "$tls_min" -eq 1 ]; then
    feats="$feats,coex-spike-tls-min"
    if [ "$tls_opt" = O2 ]; then
        stem="${stem}_tlsmin"
    else
        stem="${stem}_tlsmin${tls_opt}"
    fi
    # One target directory per level: the MbedTLS build script may not notice a change of the
    # C flags.
    target="${target}-tlsmin-${tls_opt}"
    if [ "$tls_opt" != Os ]; then
        tls_cflags="-mlongcalls -ffunction-sections -fdata-sections"
        tls_cflags="$tls_cflags -include $here/coex-spike-mbedtls-opt.h -DCOEX_MBEDTLS_OPT=$tls_opt"
    fi
else
    feats="$feats,coex-spike-tls-full"
fi
if [ "$sta_ota" -eq 1 ]; then
    feats="$feats,coex-spike-sta-ota"
    stem="${stem}_staota"
fi

# Per-package opt-levels through `cargo --config` (a profile in the config overrides the one in
# Cargo.toml).
config=()
if [ -n "$crypto_opt" ]; then
    v="$(opt_value "$crypto_opt")"
    for p in p256 crypto-bigint primeorder primefield elliptic-curve sha2 aes; do
        config+=(--config "profile.release.package.$p.opt-level=$v")
    done
    stem="${stem}_crypto${crypto_opt}"
fi
if [ -n "$radio_opt" ]; then
    v="$(opt_value "$radio_opt")"
    config+=(--config "profile.release.package.esp-radio.opt-level=$v")
    stem="${stem}_radio${radio_opt}"
fi

# shellcheck disable=SC1091
. "$HOME/export-esp.sh"
# A dev image: never with the release (or any) OTA key.
unset EM_OTA_PUBKEY
(
    cd -- "$fw"
    if [ -n "$tls_cflags" ]; then
        export CFLAGS_xtensa_esp32s3_none_elf="$tls_cflags"
    fi
    CARGO_TARGET_DIR="$target" cargo "${config[@]}" build --locked --release \
        --bin xiao_esp32s3_companion --no-default-features --features "$feats"
)
elf="$target/xtensa-esp32s3-none-elf/release/xiao_esp32s3_companion"
mkdir -p -- "$out"
cp -- "$elf" "$out/$stem.elf"
espflash save-image --chip esp32s3 --flash-size 8mb \
    --partition-table "$fw/partitions/xiao_esp32s3.csv" "$elf" "$out/$stem.bin" >/dev/null
bytes="$(stat -c %s -- "$out/$stem.bin")"
printf 'features: %s\n' "$feats"
if [ -n "$tls_cflags" ]; then
    printf 'MbedTLS C flags: %s\n' "$tls_cflags"
fi
if [ "${#config[@]}" -gt 0 ]; then
    printf 'config: %s\n' "${config[*]}"
fi
printf 'app image: %s (%s bytes, %s KiB; ota_1 slot 1776 KiB)\n' "$out/$stem.bin" "$bytes" \
    "$((bytes / 1024))"
xtensa-esp32s3-elf-size -A "$out/$stem.elf" |
    awk '$1 ~ /^\.(text|rodata|flash\.text|flash\.rodata|rwtext|rwtext\.wifi|rwdata_dummy|data|data\.wifi|bss|stack|dram2_uninit|vectors)$/'
printf 'flash with: cargo xtask flash xiaos3 --image %s --serial <MAC>\n' "$out/$stem.elf"
