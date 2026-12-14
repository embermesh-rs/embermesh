#!/usr/bin/env bash
# The T-Deck handheld OTA hardware test (bench only): builds the test images with throwaway OTA
# keys, drives the `ota-bench` image's console and web upload page through tdeck_ota.py, checks
# the logs for leaked WiFi secrets, and puts the normal image back.
#
#   tdeck-ota.sh keygen <dir>                         a throwaway OTA key in <dir> (outside git)
#   tdeck-ota.sh prep <key-a> <key-b> <pkg-dir>       build the bench image (key A) and the test
#                                                     packages: signed-newer, signed-older (key A),
#                                                     foreign (key B), unsigned-bench
#   tdeck-ota.sh flash-bench <MAC>                    flash the ota-bench image `prep` built
#   tdeck-ota.sh run <MAC> <run-dir> <pkg-dir> <scenario>...   see tdeck_ota.py (creds a b c d
#                                                     e f g h reflash); ends with `leaks`
#   tdeck-ota.sh leaks <file>...                      grep files for the WiFi SSID and PSK
#   tdeck-ota.sh final <MAC>                          build and flash the normal image
#
# The keys come from `cargo xtask ota-keygen` into a directory outside any git work tree; never
# the release key. Each key directory holds em-ota-signing-key.hex (passed to `cargo xtask
# sign --key-file`, never read here) and `pubkey` (written by `keygen`).
#
# "Newer" and "older" need another version than the running one. EmberMesh has no version
# override, so `prep` sets the EmberMesh revision in embermesh/src/version.rs for those two
# builds only and puts the file back with `git checkout` (it refuses to start when the file has
# local changes). The bump is never committed.
#
# The WiFi name and password come from ~/.config/embermesh/hil-wifi.env (EM_HIL_WIFI_SSID,
# EM_HIL_WIFI_PSK; EM_HIL_WIFI_ENV names another path). They reach the helper through its
# environment only and are never printed; `leaks` prints only whether a secret was found.
#
# The ota-bench image prints the web window's code on its console: bench only. Address the
# board by MAC only; stop any other reader of the port first. Never on a node in use.
# Run as: bash --noprofile --norc tdeck-ota.sh ...
set -euo pipefail
umask 077

die() {
    printf 'tdeck-ota.sh: %s\n' "$*" >&2
    exit 1
}

here="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
repo="$(cd -- "$here/../../../.." && pwd)"
version_rs="$repo/embermesh/src/version.rs"
out="$repo/fw-esp/out"

check_mac() {
    [[ "$1" =~ ^([0-9A-F]{2}:){5}[0-9A-F]{2}$ ]] || die "MAC must be AA:BB:CC:DD:EE:FF"
}

load_wifi() {
    local f="${EM_HIL_WIFI_ENV:-$HOME/.config/embermesh/hil-wifi.env}"
    [ -f "$f" ] || die "no WiFi env file at $f"
    set -a
    # shellcheck disable=SC1090
    . "$f"
    set +a
    [ -n "${EM_HIL_WIFI_SSID:-}" ] || die "EM_HIL_WIFI_SSID not set in $f"
}

outside_git() {
    if git -C "$1" rev-parse --is-inside-work-tree >/dev/null 2>&1; then
        die "$1 is inside a git work tree; keys and packages stay outside"
    fi
}

pubkey_of() {
    local k
    k="$(cat -- "$1/pubkey")"
    [[ "$k" =~ ^[0-9a-f]{64}$ ]] || die "$1/pubkey is not 64 hex digits"
    printf '%s' "$k"
}

# Builds the T-Deck companion with the key of $1 (a key directory) and the extra flags.
build() {
    local key="$1"
    shift
    (cd "$repo" && EM_OTA_PUBKEY="$(pubkey_of "$key")" cargo xtask build lilygo-tdeck companion "$@")
}

sign() {
    (cd "$repo" && cargo xtask sign "$1" --key-file "$2/em-ota-signing-key.hex")
}

# Sets the EmberMesh revision (the last version digit) to $1 in the work tree.
set_revision() {
    sed -i -E \
        -e "s/^(pub const EMBERMESH_REVISION: u32 = )[0-9]+;/\1$1;/" \
        -e "s/(concat!\((\"[^\"]*\", )?\"[0-9]+\.[0-9]+\.[0-9]+\", \"\.\", \")[0-9]+(\"\))/\1$1\3/" \
        "$version_rs"
}

cmd_prep() {
    [ "$#" -eq 3 ] || die "prep <key-a> <key-b> <pkg-dir>"
    local a b pkg base
    a="$(cd -- "$1" && pwd)"
    b="$(cd -- "$2" && pwd)"
    mkdir -p "$3"
    pkg="$(cd -- "$3" && pwd)"
    outside_git "$a"
    outside_git "$b"
    outside_git "$pkg"
    git -C "$repo" diff --quiet -- "$version_rs" || die "$version_rs has local changes"
    base="$(sed -n -E 's/^pub const VERSION: &str = concat!\("([0-9.]+)", "\.", "([0-9]+)"\);/\1.\2/p' "$version_rs")"
    [ -n "$base" ] || die "cannot read the version from $version_rs"
    local rev="${base##*.}"
    trap 'git -C "$repo" checkout -- "$version_rs"' EXIT

    build "$a" --ota-bench
    cp "$out/lilygo_tdeck_companion-ota-bench.ota" "$pkg/unsigned-bench.ota"
    printf '%s\n' "$base" >"$pkg/bench.version"

    set_revision "$((rev + 1))"
    build "$a"
    cp "$out/lilygo_tdeck_companion.ota" "$pkg/signed-newer.ota"
    sign "$pkg/signed-newer.ota" "$a"
    build "$b"
    cp "$out/lilygo_tdeck_companion.ota" "$pkg/foreign.ota"
    sign "$pkg/foreign.ota" "$b"
    printf '%s\n' "${base%.*}.$((rev + 1))" >"$pkg/newer.version"

    [ "$rev" -gt 0 ] || die "the revision is 0: no older version to build"
    set_revision "$((rev - 1))"
    build "$a"
    cp "$out/lilygo_tdeck_companion.ota" "$pkg/signed-older.ota"
    sign "$pkg/signed-older.ota" "$a"
    printf '%s\n' "${base%.*}.$((rev - 1))" >"$pkg/older.version"

    git -C "$repo" checkout -- "$version_rs"
    trap - EXIT
    # The bench image `flash-bench` writes is still the one built first (its own file name).
    ls -l "$pkg"
}

cmd_leaks() {
    [ "$#" -ge 1 ] || die "leaks <file>..."
    load_wifi
    local found=0 f
    for f in "$@"; do
        [ -f "$f" ] || die "no file $f"
        if [ -n "${EM_HIL_WIFI_PSK:-}" ] && grep -qaF -- "$EM_HIL_WIFI_PSK" "$f"; then
            printf 'LEAK: the WiFi PSK is in %s\n' "$f"
            found=1
        fi
        if grep -qaF -- "$EM_HIL_WIFI_SSID" "$f"; then
            printf 'LEAK: the WiFi SSID is in %s\n' "$f"
            found=1
        fi
    done
    unset EM_HIL_WIFI_PSK EM_HIL_WIFI_SSID
    if [ "$found" -eq 0 ]; then
        printf 'no secret found in %d file(s)\n' "$#"
    fi
    return "$found"
}

[ "$#" -ge 1 ] || die "usage: see the header of tdeck-ota.sh"
sub="$1"
shift
case "$sub" in
    keygen)
        [ "$#" -eq 1 ] || die "keygen <dir>"
        mkdir -p "$1"
        outside_git "$1"
        (cd "$repo" && cargo xtask ota-keygen "$(cd -- "$1" && pwd)") | tee /dev/stderr |
            sed -n -E 's/.*EM_OTA_PUBKEY=([0-9a-f]{64}).*/\1/p' | head -n 1 >"$1/pubkey"
        pubkey_of "$1" >/dev/null
        ;;
    prep) cmd_prep "$@" ;;
    flash-bench)
        [ "$#" -eq 1 ] || die "flash-bench <MAC>"
        check_mac "$1"
        (cd "$repo" && cargo xtask flash lilygo-tdeck companion --ota-bench --serial "$1")
        ;;
    run)
        [ "$#" -ge 4 ] || die "run <MAC> <run-dir> <pkg-dir> <scenario>..."
        check_mac "$1"
        mkdir -p "$2"
        outside_git "$2"
        load_wifi
        rc=0
        python3 -I -u "$here/tdeck_ota.py" "$@" || rc=$?
        unset EM_HIL_WIFI_PSK EM_HIL_WIFI_SSID
        cmd_leaks "$2"/*.log "$2"/results.txt || rc=1
        exit "$rc"
        ;;
    leaks) cmd_leaks "$@" ;;
    final)
        [ "$#" -eq 1 ] || die "final <MAC>"
        check_mac "$1"
        # `unset`, not `env -u`: an `env` earlier on PATH (a shell installer's) may not run
        # the command at all, and then the old image would be flashed.
        (cd "$repo" && unset EM_OTA_PUBKEY && cargo xtask build lilygo-tdeck companion &&
            cargo xtask flash lilygo-tdeck companion --serial "$1")
        ;;
    *) die "unknown command: $sub" ;;
esac
