#!/usr/bin/env bash
# Build em-web (the wasm-bindgen bindings the web flasher runs) into em-web/pkg/:
# em_web.js, em_web_bg.wasm, em_web.d.ts, em_web_bg.wasm.d.ts.
#
#   .github/scripts/build-em-web.sh
#
# The wasm-bindgen CLI must be exactly the version of the `wasm-bindgen` crate in Cargo.lock (the
# CLI refuses any other). If it is not installed, it is installed with `cargo install --locked`
# into target/em-web-tools (never into the global cargo bin).
#
# wasm-opt (binaryen) shrinks the .wasm, and its output differs by version, so a release must not
# depend on what a machine happens to have. With EM_WEB_REQUIRE_WASM_OPT=1 (CI and the Release
# workflow set it) the script installs the pinned wasm-opt crate (binaryen 116) into
# target/em-web-tools, uses only that one, and fails if it cannot. Without it (a local build) the
# script uses a wasm-opt from the PATH if there is one, or skips it with a warning.
set -euo pipefail
WASM_OPT_CRATE_VERSION="0.116.1"
root="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../.." && pwd)"
cd "$root"

version="$(sed -n '/^name = "wasm-bindgen"$/{n;s/^version = "\(.*\)"$/\1/p;q}' Cargo.lock)"
if ! [[ "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
  echo "::error::cannot read the wasm-bindgen version from Cargo.lock" >&2
  exit 1
fi

tools="$root/target/em-web-tools"
cli=""
for c in "$tools/bin/wasm-bindgen" "$(command -v wasm-bindgen || true)"; do
  if [ -n "$c" ] && [ -x "$c" ] && [ "$("$c" --version)" = "wasm-bindgen $version" ]; then
    cli="$c"
    break
  fi
done
if [ -z "$cli" ]; then
  cargo install wasm-bindgen-cli --version "$version" --locked --root "$tools"
  cli="$tools/bin/wasm-bindgen"
fi

rustup target add wasm32-unknown-unknown >/dev/null 2>&1 || true
# Size-optimised, no unwinding: a panic would be an abort, and the code does not panic on input.
CARGO_PROFILE_RELEASE_OPT_LEVEL=s \
CARGO_PROFILE_RELEASE_LTO=true \
CARGO_PROFILE_RELEASE_CODEGEN_UNITS=1 \
CARGO_PROFILE_RELEASE_PANIC=abort \
CARGO_PROFILE_RELEASE_STRIP=none \
  cargo build --locked --release -p em-web --target wasm32-unknown-unknown

rm -rf em-web/pkg
"$cli" --target web --out-dir em-web/pkg --out-name em_web \
  target/wasm32-unknown-unknown/release/em_web.wasm

wasm_opt=""
if [ "${EM_WEB_REQUIRE_WASM_OPT:-0}" = "1" ]; then
  # Does nothing when this version is already installed there; replaces another version.
  cargo install wasm-opt --version "$WASM_OPT_CRATE_VERSION" --locked --root "$tools"
  wasm_opt="$tools/bin/wasm-opt"
  if ! [ -x "$wasm_opt" ] || ! "$wasm_opt" --version >/dev/null; then
    echo "::error::the pinned wasm-opt $WASM_OPT_CRATE_VERSION is missing or does not run" >&2
    exit 1
  fi
elif [ -x "$tools/bin/wasm-opt" ]; then
  wasm_opt="$tools/bin/wasm-opt"
else
  wasm_opt="$(command -v wasm-opt || true)"
fi

if [ -n "$wasm_opt" ]; then
  "$wasm_opt" --version >&2
  "$wasm_opt" -Os --enable-bulk-memory --enable-nontrapping-float-to-int --enable-sign-ext \
    --enable-mutable-globals -o em-web/pkg/em_web_bg.opt.wasm em-web/pkg/em_web_bg.wasm
  mv em-web/pkg/em_web_bg.opt.wasm em-web/pkg/em_web_bg.wasm
else
  echo "warning: wasm-opt not found: skipping it (this .wasm is not run through binaryen, so it differs from a release build)" >&2
fi

ls -l em-web/pkg
