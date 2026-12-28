#!/usr/bin/env bash
# Build one board's images for a test build (.github/workflows/test-build.yml), in the checkout of
# the commit under test. The build date is the commit's. Unlike build-images.sh, a size-gate WARN is
# only a warning here: testers need the image of a commit that is not finished. A failed build fails.
# This script may come from another commit than the one it builds.
#
#   ONLY="<bin> ..." .github/scripts/test-build-images.sh <repository dir>
set -euo pipefail
repo="${1:?repository dir}"
# With no names `build all` builds every image: here that is a mistake.
if ! [[ "${ONLY:-}" =~ [^[:space:]] ]]; then
  echo "::error::test-build-images: ONLY names no image"
  exit 1
fi
# A test build reports the plain version, never a release's.
unset EM_RELEASE_TAG
cd -- "$repo"
SOURCE_DATE_EPOCH="$(git log -1 --format=%ct)"
export ONLY SOURCE_DATE_EPOCH
log="$(mktemp)"
trap 'rm -f -- "$log"' EXIT
cargo --locked xtask build all 2>&1 | tee "$log"
if grep -q 'WARN' "$log"; then
  echo "::warning::size-gate warnings (see the build log): this commit would not pass CI"
fi
