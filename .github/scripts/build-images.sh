#!/usr/bin/env bash
# Build the images ONLY names, for one job of build.yml, and fail on a size-gate warning: the xtask
# exits 0 on one (an image over its target, low free RAM) and only prints WARN on stderr. The xtask's
# own exit status is kept. The build date is the commit's.
#
#   ONLY="<bin> ..." .github/scripts/build-images.sh [<`cargo xtask build all` options>]
set -euo pipefail
cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../.."

# With no names `build all` builds every image: here that is a mistake.
if ! [[ "${ONLY:-}" =~ [^[:space:]] ]]; then
  echo "::error::build-images: ONLY names no image"
  exit 1
fi
SOURCE_DATE_EPOCH="$(git log -1 --format=%ct)"
export ONLY SOURCE_DATE_EPOCH
log="$(mktemp)"
trap 'rm -f -- "$log"' EXIT
cargo --locked xtask build all "$@" 2>&1 | tee "$log"
if grep -q 'WARN' "$log"; then
  echo "::error::cargo xtask build all $* reported size-gate warnings"
  exit 1
fi
