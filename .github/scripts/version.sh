#!/usr/bin/env bash
# Print the firmware version from embermesh/src/version.rs: <MeshCore base>.<EmberMesh revision>,
# for example 1.19.0.1. (The Cargo package versions stay at three parts and are not used.)
#
#   .github/scripts/version.sh
set -euo pipefail
src="$(dirname -- "${BASH_SOURCE[0]}")/../../embermesh/src/version.rs"
base="$(sed -n "s/^pub const MESHCORE_BASE: &str = \"\(.*\)\";$/\1/p" "$src")"
rev="$(sed -n "s/^pub const EMBERMESH_REVISION: u32 = \([0-9][0-9]*\);$/\1/p" "$src")"
if ! [[ "$base" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || [ -z "$rev" ]; then
  echo "::error::cannot read MESHCORE_BASE and EMBERMESH_REVISION from $src" >&2
  exit 1
fi
printf "%s.%s\n" "$base" "$rev"
