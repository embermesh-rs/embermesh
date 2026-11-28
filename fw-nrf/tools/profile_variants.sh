#!/usr/bin/env bash
# Rebuilds heltec_t1_companion with profile overrides (cargo --config, Cargo.toml untouched; each
# variant has its own target dir under $OUT) and prints flash (PT_LOAD) and RAM (.data+.bss) sizes.
# Usage: tools/profile_variants.sh <outdir> <name> [--config 'k=v']...
set -euo pipefail
here="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
out="$1"; name="$2"; shift 2
bin="${BIN:-heltec_t1_companion}"
tools="$(rustc --print sysroot)/lib/rustlib/$(rustc -vV | sed -n 's/^host: //p')/bin"
cd "$here"
CARGO_TARGET_DIR="$out/$name" cargo build --release --bin "$bin" "$@" >"$out/$name.log" 2>&1 || { echo "$name: BUILD FAILED"; tail -5 "$out/$name.log"; exit 1; }
elf="$out/$name/thumbv7em-none-eabihf/release/$bin"
"$tools/llvm-size" -A "$elf" | awk -v n="$name" '$1==".vector_table"||$1==".text"||$1==".rodata"||$1==".data"{f+=$2} $1==".bss"{b=$2} $1==".data"{d=$2} END{printf "%-28s flash %7d (%d KiB)  data+bss %7d (%d KiB)\n", n, f, f/1024, b+d, (b+d)/1024}'
