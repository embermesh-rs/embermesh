#!/usr/bin/env bash
# Check a release tag and print what it says, as lines for $GITHUB_OUTPUT:
#
#   tag=v1.19.0.1-rc.8
#   version=1.19.0.1
#   prerelease=true
#
# v<a.b.c.d>-rc.<n> is a pre-release, v<a.b.c.d> a final release; anything else is refused. This
# is the one place where the release scripts and workflows decide which of the two a tag is
# (release-manifest.py has the same rule for the manifest's `prerelease`; the publish job checks
# that both agree).
#
#   .github/scripts/release-tag.sh <tag>      (or refs/tags/<tag>; refs/heads/... is refused)
set -euo pipefail
ref="${1:?a tag}"
tag="${ref#refs/tags/}"
if ! [[ "$tag" =~ ^v([0-9]+\.[0-9]+\.[0-9]+\.[0-9]+)(-rc\.[0-9]+)?$ ]]; then
  echo "::error::$ref is not a release tag: use one like v1.19.0.1-rc.1 (a pre-release) or v1.19.0.1 (a final release)" >&2
  exit 1
fi
prerelease=false
[ -z "${BASH_REMATCH[2]}" ] || prerelease=true
printf 'tag=%s\nversion=%s\nprerelease=%s\n' "$tag" "${BASH_REMATCH[1]}" "$prerelease"
