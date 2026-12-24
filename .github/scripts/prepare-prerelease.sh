#!/usr/bin/env bash
# Get the checkout ready to tag as a release, and print its tag: v<version>-rc.<n> for a
# pre-release, v<version> for a final one.
#
# <version> is the four-part firmware version (MeshCore base + EmberMesh revision, for example
# 1.19.0.1). It must be the one in embermesh/src/version.rs: the firmware reports that, so a tag
# for another version would name a build that says something else. Giving it is a check, not a
# choice. <n> counts that version's pre-releases (from the tags).
#
# .github/ember-meshcore-ref gets the full commit that the ember-meshcore ref (the argument, or the
# one the file names) stands for now, so the tag builds the same library code for ever (the commit
# the workflow makes holds the file; the branch keeps its own).
#
# A final release needs the kind `final`, its version typed once more as <confirmation>, its summary,
# docs/releases/v<version>.md (see release-summary.sh), and a full commit in
# .github/ember-meshcore-ref on the branch already: the library that CI tested with this commit. So
# it takes no other ref as an argument. That CI passed is checked by check-ci-green.sh, in a job of
# its own.
#
#   .github/scripts/prepare-prerelease.sh [version] [ember-meshcore-ref] [pre-release|final] [confirmation]
set -euo pipefail
here="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"

current="$("$here/version.sh")"
version="${1:-}"
version="${version#v}"
version="${version:-$current}"
kind="${3:-pre-release}"
confirmation="${4:-}"
if ! [[ "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
  echo "::error::$version isn't a version (like 1.19.0.1)" >&2
  exit 1
fi
if [ "$version" != "$current" ]; then
  echo "::error::embermesh/src/version.rs says $current, not $version: change it there first" >&2
  exit 1
fi
if git rev-parse -q --verify "refs/tags/v$version" > /dev/null; then
  echo "::error::The tag v$version exists already. If its release is published, bump EMBERMESH_REVISION (or MESHCORE_BASE) first. If not (\"Start the release\" or the Release workflow failed), do not tag again: run the Release workflow on that tag (Actions, Release, Run workflow, Use workflow from: Tags, v$version)" >&2
  exit 1
fi

case "$kind" in
  pre-release)
    if [ -n "$confirmation" ]; then
      echo "::error::A version is typed to confirm a final release, but the kind is pre-release: choose one" >&2
      exit 1
    fi
    n=1
    while git rev-parse -q --verify "refs/tags/v$version-rc.$n" > /dev/null; do
      n=$((n + 1))
    done
    tag="v$version-rc.$n"
    ;;
  final)
    if [ "${confirmation#v}" != "$version" ]; then
      echo "::error::To confirm the final release, type its version: $version (got \"$confirmation\")" >&2
      exit 1
    fi
    if [ -n "${2:-}" ]; then
      echo "::error::A final release is built with the commit in .github/ember-meshcore-ref, which CI tested: leave ember_meshcore_ref empty (got \"$2\")" >&2
      exit 1
    fi
    tag="v$version"
    "$here/release-summary.sh" "$tag" > /dev/null
    ;;
  *)
    echo "::error::\"$kind\" isn't a kind of release: pre-release or final" >&2
    exit 1
    ;;
esac

# A tag that the Release workflow would refuse is not made (one that is too long, say).
"$here/release-tag.sh" "$tag" > /dev/null

file="$here/../ember-meshcore-ref"
ref="${2:-$("$here/ember-meshcore-ref.sh" "$file")}"
if [ "$kind" = final ] && ! [[ "$ref" =~ ^[0-9a-f]{40}$ ]]; then
  echo "::error::.github/ember-meshcore-ref names \"$ref\". Before a final release, put the full ember-meshcore commit there with a pull request, and let CI pass (docs/develop/contributing.md)" >&2
  exit 1
fi
sha="$("$here/ember-meshcore-sha.sh" "$ref")"
# The hash of an annotated tag is 40 hex digits too, but check-final-tag.sh would refuse that final
# for ever.
if [ "$kind" = final ] && [ "$sha" != "$ref" ]; then
  echo "::error::.github/ember-meshcore-ref names $ref, which is a tag's own hash, not a commit. Put the commit it stands for, $sha, there with a pull request, and let CI pass (docs/develop/contributing.md)" >&2
  exit 1
fi
{
  sed -n '/^#/p' "$file"
  printf '# For %s: the commit of %s when it was tagged.\n%s\n' "$tag" "$ref" "$sha"
} > "$file.new"
mv "$file.new" "$file"

printf '%s\n' "$tag"
