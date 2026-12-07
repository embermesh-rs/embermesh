#!/usr/bin/env bash
# Build em-web (the wasm-bindgen bindings the web flasher runs) into em-web/pkg/:
# em_web.js, em_web_bg.wasm, em_web.d.ts, em_web_bg.wasm.d.ts.
#
#   .github/scripts/build-em-web.sh
#
# The wasm-bindgen CLI must be exactly the version of the `wasm-bindgen` crate in Cargo.lock (the
# CLI refuses any other). If it is not installed, it is installed with `cargo install --locked`
# into target/em-web-tools (never into the global cargo bin). wasm-opt (binaryen) is run when it
# is on the PATH.
set -euo pipefail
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

if command -v wasm-opt >/dev/null 2>&1; then
  wasm-opt -Os --enable-bulk-memory --enable-nontrapping-float-to-int --enable-sign-ext \
    --enable-mutable-globals -o em-web/pkg/em_web_bg.opt.wasm em-web/pkg/em_web_bg.wasm
  mv em-web/pkg/em_web_bg.opt.wasm em-web/pkg/em_web_bg.wasm
else
  echo "wasm-opt not found: skipping (the .wasm is not run through binaryen)" >&2
fi

ls -l em-web/pkg
