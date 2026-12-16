#!/bin/bash
# Rebuilds golden.txt from ZephCore 1.19.1's own chunk code on the host: its tests/support/lfs
# littlefs shim, ZephyrFsChunks.c and ZephyrFsUtil.c, over Zephyr's littlefs.
#   build.sh <ZephCore 1.19.1 tree> <littlefs source dir> <output dir>
# The tree is only read. Needs gcc and g++.
set -euo pipefail
zc=$1; lfs=$2; out=$3
mkdir -p "$out"
inc="-I$zc/tests/support/lfs -I$zc/tests/support -I$zc/zephcore/adapters/datastore -I$lfs"
here=$(cd "$(dirname "$0")" && pwd)
g++ -std=c++17 -O1 $inc -c "$here/oracle.cpp" -o "$out/oracle.o"
g++ -std=c++17 -O1 $inc -c "$zc/tests/support/lfs/host_fs.cpp" -o "$out/host_fs.o"
for f in lfs lfs_util; do
  gcc -O1 -w -D__maybe_unused="__attribute__((unused))" -DLFS_NO_ASSERT -DLFS_NO_DEBUG \
    -DLFS_NO_WARN -DLFS_NO_ERROR -I"$lfs" -c "$lfs/$f.c" -o "$out/$f.o"
done
for f in ZephyrFsChunks ZephyrFsUtil; do
  gcc -O1 $inc -c "$zc/zephcore/adapters/datastore/$f.c" -o "$out/$f.o"
done
g++ "$out"/*.o -o "$out/oracle"
"$out/oracle" > "$here/golden.txt"
# The power-cut states (see em-app/tests/zephcore_chunks.rs, `emit_cut_states`).
"$out/oracle" "$here/cut_states.txt" > "$here/cut_golden.txt"
