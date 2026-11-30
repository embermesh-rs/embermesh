#!/usr/bin/env bash
# Builds the dev-only `net_spike_esp` image with the test WiFi and the broker of broker.sh baked in,
# flashes it to one ESP32-S3 board with `cargo xtask flash --image`, and captures its log.
#
#   spike.sh <broker-dir> <board> <MAC> <backup-dir> <log> [seconds] [public host:port] [public CA]
#
# <broker-dir> is a directory from `broker.sh gen`; <board> an xtask ESP32-S3 board name
# (xiao-esp32s3, rak3112); <backup-dir> a current `cargo xtask backup` of that very board (xtask
# needs it to flash over another image). The WiFi credentials come from
# ~/.config/embermesh/hil-wifi.env (EM_HIL_WIFI_SSID, EM_HIL_WIFI_PSK; override the path with
# EM_HIL_WIFI_ENV). The log is captured for [seconds] (default 120) into <log>. The public server
# (default one.one.one.one:443, CA from the system store) gets TLS handshakes only.
#
# The credentials end up in the image and in rustc's dependency files: the script deletes the
# spike's build outputs when it ends, and never prints the credentials. Put the board back with
# `cargo xtask restore` afterwards. Run as: bash --noprofile --norc spike.sh ...
set -euo pipefail
umask 077

die() {
    printf 'spike.sh: %s\n' "$*" >&2
    exit 1
}

[ "$#" -ge 5 ] && [ "$#" -le 8 ] || die "usage: spike.sh <broker-dir> <board> <MAC> <backup-dir> <log> [seconds] [public host:port] [public CA]"
broker="$(cd -- "$1" && pwd)"
board="$2"
mac="$3"
backup="$4"
log="$5"
secs="${6:-120}"
public="${7:-one.one.one.one:443}"
public_ca="${8:-/etc/ssl/certs/SSL.com_Root_Certification_Authority_ECC.pem}"

[[ "$mac" =~ ^([0-9A-F]{2}:){5}[0-9A-F]{2}$ ]] || die "MAC must be AA:BB:CC:DD:EE:FF"
[[ "$secs" =~ ^[0-9]+$ ]] || die "seconds must be a number"
case "$board" in
    xiao-esp32s3 | xiaos3) prefix=xiao_esp32s3 ;;
    rak3112) prefix=rak3112 ;;
    *) die "not an ESP32-S3 board: $board" ;;
esac
[ -f "$broker/ca.crt" ] && [ -f "$broker/mqtt.pass" ] || die "$broker is not a broker.sh gen directory"
[ -f "$public_ca" ] || die "no public CA at $public_ca"
port="/dev/serial/by-id/usb-Espressif_USB_JTAG_serial_debug_unit_${mac}-if00"
[ -e "$port" ] || die "no board with MAC $mac"

here="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
fw="$(cd -- "$here/../../.." && pwd)"
repo="$(cd -- "$fw/.." && pwd)"
target="${CARGO_TARGET_DIR:-$repo/target/p9-spike}"
out="$target/xtensa-esp32s3-none-elf/release"

# xtask flashes only images named for the board; the spike uses no board pins, so the same ELF
# serves every ESP32-S3 board and is flashed under the board's prefix.
flash_elf="$target/${prefix}_net_spike"

cleanup() {
    # The image and rustc's dependency files hold the credentials.
    rm -rf -- "$flash_elf" "$out/net_spike_esp" "$out/net_spike_esp.d" "$out"/deps/net_spike_esp-* \
        "$out"/.fingerprint/fw-esp-*/bin-net_spike_esp* 2>/dev/null || true
}
trap cleanup EXIT

wifi_env="${EM_HIL_WIFI_ENV:-$HOME/.config/embermesh/hil-wifi.env}"
[ -f "$wifi_env" ] || die "no WiFi env file at $wifi_env"
set -a
# shellcheck disable=SC1090
. "$wifi_env"
set +a
[ -n "${EM_HIL_WIFI_SSID:-}" ] || die "EM_HIL_WIFI_SSID not set in $wifi_env"

# shellcheck disable=SC1091
. "$HOME/export-esp.sh"
(
    cd -- "$fw"
    EM_SPIKE_WIFI_SSID="$EM_HIL_WIFI_SSID" \
    EM_SPIKE_WIFI_PSK="${EM_HIL_WIFI_PSK:-}" \
    EM_SPIKE_BROKER="$(cat -- "$broker/host")" \
    EM_SPIKE_MQTT_USER="$(cat -- "$broker/mqtt.user")" \
    EM_SPIKE_MQTT_PASS="$(cat -- "$broker/mqtt.pass")" \
    EM_SPIKE_CA="$broker/ca.crt" \
    EM_SPIKE_PUBLIC="$public" \
    EM_SPIKE_PUBLIC_CA="$public_ca" \
    CARGO_TARGET_DIR="$target" \
        cargo build --release --bin net_spike_esp --features wifi,net-spike
)
unset EM_HIL_WIFI_SSID EM_HIL_WIFI_PSK

size_line="$(xtensa-esp32s3-elf-size "$out/net_spike_esp" | tail -n 1)"
printf 'image size (text data bss): %s\n' "$(printf '%s' "$size_line" | awk '{print $1, $2, $3}')"

cp -- "$out/net_spike_esp" "$flash_elf"
(cd -- "$repo" && sg dialout -c "cargo xtask flash $board --image $flash_elf --serial $mac --backup $backup")
cleanup

real="$(readlink -f -- "$port")"
sg dialout -c "stty -F $real raw -echo 115200 && timeout $secs cat $real" >"$log" || true
printf 'log captured in %s\n' "$log"
