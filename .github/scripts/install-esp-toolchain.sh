#!/usr/bin/env bash
# Install what fw-esp and `cargo xtask build all` need for the ESP32-S3 images: the Espressif Rust
# toolchain (rustup toolchain `esp`, with the Xtensa GCC and clang) from espup, and espflash. Each
# piece is skipped when it is already there at the pinned version (a cache hit in CI, or a developer
# machine). Under GitHub Actions it also exports LIBCLANG_PATH and the Xtensa GCC directory to the
# following steps, as `. ~/export-esp.sh` does in a shell.
#
#   .github/scripts/install-esp-toolchain.sh
#
# The pins. The espup cache key in .github/actions/esp-toolchain hashes this file, so a bump here
# refreshes the cache. The toolchain version matches fw-esp/README.md and the `release: 1.97.`
# check in xtask.
set -euo pipefail

ESPUP_VERSION=0.19.0
ESPFLASH_VERSION=4.7.0
ESP_RUST_VERSION=1.97.0.0
# What `rustc -vV` reports for it (a 1.97 nightly build): the check xtask makes too.
ESP_RUST_RELEASE_RE='^release: 1\.97\.'

export_file="$HOME/export-esp.sh"
# Not the repository's directory: its rust-toolchain.toml would select a toolchain for cargo install.
cd "${RUNNER_TEMP:-$HOME}"

installed_version() { # <program>: the version number it prints, or nothing
  "$1" --version 2>/dev/null | grep -Eo '[0-9]+\.[0-9]+\.[0-9]+' | head -n 1 || true
}

# A variable, not a pipe into grep -q: grep exits early and pipefail turns rustc's SIGPIPE into a failure.
esp_rust_ok() { local vv; vv="$(rustc +esp -vV 2>/dev/null)" && grep -q "$ESP_RUST_RELEASE_RE" <<< "$vv"; }

need_espup=0 need_espflash=0 need_esp_rust=0
[ "$(installed_version espup)" = "$ESPUP_VERSION" ] || need_espup=1
[ "$(installed_version espflash)" = "$ESPFLASH_VERSION" ] || need_espflash=1
if ! [ -f "$export_file" ] || ! esp_rust_ok; then
  need_esp_rust=1
fi

# espflash links libudev (serialport); the runner image does not always have the headers.
if [ "$need_espflash" = 1 ] && [ -n "${GITHUB_ACTIONS:-}" ]; then
  sudo apt-get update
  sudo apt-get install -y --no-install-recommends libudev-dev pkg-config
fi
if [ "$need_espup" = 1 ] || [ "$need_esp_rust" = 1 ]; then
  [ "$need_espup" = 0 ] || cargo +stable install --locked espup --version "$ESPUP_VERSION"
  espup install --targets esp32s3 --toolchain-version "$ESP_RUST_VERSION"
fi
[ "$need_espflash" = 0 ] || cargo +stable install --locked espflash --version "$ESPFLASH_VERSION"

# Fail here, not in the middle of a build, if the pieces do not work together.
esp_rust_ok
espflash --version

if [ -n "${GITHUB_ENV:-}" ] && [ -n "${GITHUB_PATH:-}" ]; then
  # shellcheck source=/dev/null
  . "$export_file"
  echo "LIBCLANG_PATH=$LIBCLANG_PATH" >> "$GITHUB_ENV"
  dirname -- "$(command -v xtensa-esp32s3-elf-gcc)" >> "$GITHUB_PATH"
fi
