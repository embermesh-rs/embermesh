#!/usr/bin/env bash
# Fuzzes the Lua runtime with AddressSanitizer and UndefinedBehaviorSanitizer:
#
#   em-lua/fuzz/run.sh block|malloc <libFuzzer arguments>
#
#   block   the interpreter as it is shipped, in one memory block
#   malloc  each of Lua's allocations by itself, so that AddressSanitizer sees an access past one
#
# For example `run.sh malloc -max_total_time=1800`. Inputs that find something new are kept in
# fuzz/corpus/<mode>, and the ones that crash in fuzz/artifacts/<mode>.
# Needs: a nightly Rust (EM_FUZZ_TOOLCHAIN, default "nightly"), clang and a C++ compiler.
#
# With EM_FUZZ_TARGET=i686-unknown-linux-gnu it fuzzes in 32 bits, as on the ESP32-S3. That needs
# the nightly's rust-src component, and clang's sanitizer runtime and a C++ library for that target.
set -euo pipefail
cd "$(dirname "$0")"
mode=${1:?block or malloc}
shift
host=$(rustc +"${EM_FUZZ_TOOLCHAIN:-nightly}" -vV | sed -n 's/^host: //p')
target=${EM_FUZZ_TARGET:-$host}
out=${CARGO_TARGET_DIR:-$PWD/target}/$mode

# The instrumentation cargo-fuzz uses, for Rust and for C.
export RUSTFLAGS="--cfg fuzzing -Zsanitizer=address -Ccodegen-units=1 -Cpasses=sancov-module \
-Cllvm-args=-sanitizer-coverage-level=4 -Cllvm-args=-sanitizer-coverage-inline-8bit-counters \
-Cllvm-args=-sanitizer-coverage-pc-table -Cllvm-args=-sanitizer-coverage-trace-compares"
EMLUA_CFLAGS="-g -DLUAI_ASSERT -fsanitize=address,fuzzer-no-link,undefined \
-fsanitize-trap=undefined"
case $mode in
  block) ;;
  malloc) EMLUA_CFLAGS+=" -DEMLUA_MALLOC" ;;
  *) echo "block or malloc" >&2; exit 2 ;;
esac
export EMLUA_CFLAGS
export "CC_${target//-/_}=clang"
name=$mode
std=()
if [ "$target" != "$host" ]; then
  # Rust comes with neither a standard library nor a sanitizer runtime for this target.
  std=(-Zbuild-std)
  RUSTFLAGS+=" -Zexternal-clangrt -Clinker=clang -Clink-arg=--target=$target -Clink-arg=-fsanitize=address"
  export "CXX_${target//-/_}=clang++"
  name=$mode-$target
fi

cargo +"${EM_FUZZ_TOOLCHAIN:-nightly}" build --locked --release "${std[@]}" --target "$target" \
  --target-dir "$out"
mkdir -p "corpus/$name" "artifacts/$name" "seeds"
# The test scripts to start from, behind the two bytes of options.
for f in ../tests/scripts/*.lua; do
  { printf '\x0f\x01'; cat "$f"; } > "seeds/$(basename "$f")"
done
# An app's state is given up, not closed, at its end; everything it had is freed with it.
exec "$out/$target/release/app" -dict=lua.dict -max_len=6000 -timeout=10 -rss_limit_mb=4096 \
  -artifact_prefix="artifacts/$name/" "$@" "corpus/$name" seeds
