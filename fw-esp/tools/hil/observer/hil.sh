#!/usr/bin/env bash
# The observer hardware-test runner: drives one ESP32-S3 observer over its USB console against
# the broker of broker.sh, and checks the logs for leaked secrets.
#
#   hil.sh creds  <broker-dir> <MAC> <log> <tls 0|1|2> [port]  set WiFi + MQTT credentials
#   hil.sh cmd    <MAC> <log> <command>...                     run console commands
#   hil.sh ca     <MAC> <log> <pem>                            paste a CA (`set mqtt.ca begin`)
#   hil.sh watch  <MAC> <log> <seconds>                        capture the console
#   hil.sh sub    <broker-dir> <out> <seconds>                 capture the broker's meshcore/#
#   hil.sh leaks  <broker-dir> <file>...                       grep files for the PSK/password
#
# The WiFi credentials come from ~/.config/embermesh/hil-wifi.env (EM_HIL_WIFI_SSID,
# EM_HIL_WIFI_PSK; override the path with EM_HIL_WIFI_ENV). They reach the helper through its
# environment only and are never printed; `leaks` prints only whether a secret was found, never
# the secret or the matching line. The broker password is <broker-dir>/mqtt.pass.
#
# Address the board by MAC only. Stop any other reader of the port first. The serial port needs
# the dialout group: the script runs the helper under `sg dialout`.
# Run as: bash --noprofile --norc hil.sh ...
set -euo pipefail
umask 077

die() {
    printf 'hil.sh: %s\n' "$*" >&2
    exit 1
}

here="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
helper="$here/obs_cli.py"

load_wifi() {
    local f="${EM_HIL_WIFI_ENV:-$HOME/.config/embermesh/hil-wifi.env}"
    [ -f "$f" ] || die "no WiFi env file at $f"
    set -a
    # shellcheck disable=SC1090
    . "$f"
    set +a
    [ -n "${EM_HIL_WIFI_SSID:-}" ] || die "EM_HIL_WIFI_SSID not set in $f"
}

# Runs the helper with the dialout group. The arguments are quoted for `sg -c`; they never hold
# a secret (those travel in the environment, which sg passes on).
run_helper() {
    local q
    q="$(printf '%q ' python3 -I -u "$helper" "$@")"
    sg dialout -c "$q"
}

cmd_leaks() {
    [ "$#" -ge 2 ] || die "leaks <broker-dir> <file>..."
    local dir="$1"
    shift
    load_wifi
    local pass found=0 f
    pass="$(cat -- "$dir/mqtt.pass")"
    for f in "$@"; do
        [ -f "$f" ] || die "no file $f"
        if [ -n "${EM_HIL_WIFI_PSK:-}" ] && grep -qaF -- "$EM_HIL_WIFI_PSK" "$f"; then
            printf 'LEAK: the WiFi PSK is in %s\n' "$f"
            found=1
        fi
        if grep -qaF -- "$pass" "$f"; then
            printf 'LEAK: the MQTT password is in %s\n' "$f"
            found=1
        fi
    done
    unset pass EM_HIL_WIFI_PSK EM_HIL_WIFI_SSID
    if [ "$found" -eq 0 ]; then
        printf 'no secret found in %d file(s)\n' "$#"
    fi
    return "$found"
}

[ "$#" -ge 1 ] || die "usage: see the header of hil.sh"
sub="$1"
shift
case "$sub" in
    creds)
        [ "$#" -ge 4 ] && [ "$#" -le 5 ] || die "creds <broker-dir> <MAC> <log> <tls> [port]"
        dir="$(cd -- "$1" && pwd)"
        [[ "$4" =~ ^[0-2]$ ]] || die "tls must be 0, 1 or 2"
        load_wifi
        run_helper creds "$2" "$3" "$dir" "${@:4}"
        ;;
    cmd | ca | watch) run_helper "$sub" "$@" ;;
    sub)
        [ "$#" -eq 3 ] || die "sub <broker-dir> <out> <seconds>"
        [[ "$3" =~ ^[0-9]+$ ]] || die "seconds must be a number"
        timeout "$3" bash --noprofile --norc "$here/broker.sh" sub "$1" >>"$2" 2>&1 || true
        ;;
    leaks) cmd_leaks "$@" ;;
    *) die "unknown command: $sub" ;;
esac
