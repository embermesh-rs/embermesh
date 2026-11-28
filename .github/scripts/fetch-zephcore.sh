#!/usr/bin/env bash
# Fetch the pinned ZephCore tree (public) into <dir>/zephcore and print the line that points the
# host oracle tests at it (for $GITHUB_ENV). The tests em-radio p5c_oracle and em-conformance
# p3_cli compile pieces of ZephCore's C++ with the runner's g++.
#
#   ZEPHCORE_URL=... ZEPHCORE_SHA=... .github/scripts/fetch-zephcore.sh <dir>
set -euo pipefail
dir="${1:?usage: fetch-zephcore.sh <dir>}"
git init -q "$dir/zephcore"
git -C "$dir/zephcore" remote add origin "$ZEPHCORE_URL"
git -C "$dir/zephcore" fetch -q --depth 1 origin "$ZEPHCORE_SHA"
git -C "$dir/zephcore" -c advice.detachedHead=false checkout -q FETCH_HEAD
test "$(git -C "$dir/zephcore" rev-parse HEAD)" = "$ZEPHCORE_SHA"
echo "ZEPHCORE_UPSTREAM=$dir/zephcore"
