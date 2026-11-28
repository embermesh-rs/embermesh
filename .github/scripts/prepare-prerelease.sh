#!/usr/bin/env bash
# Get the checkout ready to tag as a pre-release, and print its tag: v<version>-rc.<n>.
#
# <version> is the four-part firmware version (MeshCore base + EmberMesh revision, for example
# 1.18.0.1). It must be the one in embermesh/src/version.rs: the firmware reports that, so a tag
# for another version would name a build that says something else. Giving it is a check, not a
# choice. <n> counts that version's pre-releases (from the tags). With an ember-meshcore ref, it
# is written to .github/ember-meshcore-ref (the commit the workflow makes holds it).
#
#   .github/scripts/prepare-prerelease.sh [version] [ember-meshcore-ref]
set -euo pipefail
here="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"

current="$("$here/version.sh")"
version="${1:-}"
version="${version#v}"
version="${version:-$current}"
if ! [[ "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
  echo "::error::$version isn't a version (like 1.18.0.1)" >&2
  exit 1
fi
if [ "$version" != "$current" ]; then
  echo "::error::embermesh/src/version.rs says $current, not $version: change it there first" >&2
  exit 1
fi
if git rev-parse -q --verify "refs/tags/v$version" > /dev/null; then
  echo "::error::v$version is already released: bump EMBERMESH_REVISION (or MESHCORE_BASE) first" >&2
  exit 1
fi

n=1
while git rev-parse -q --verify "refs/tags/v$version-rc.$n" > /dev/null; do
  n=$((n + 1))
done
tag="v$version-rc.$n"

ref="${2:-}"
if [ -n "$ref" ]; then
  if ! [[ "$ref" =~ ^[A-Za-z0-9][A-Za-z0-9._/-]*$ ]]; then
    echo "::error::\"$ref\" isn't a git ref" >&2
    exit 1
  fi
  file="$here/../ember-meshcore-ref"
  { sed -n '/^#/p' "$file"; printf '%s\n' "$ref"; } > "$file.new"
  mv "$file.new" "$file"
fi

printf '%s\n' "$tag"
