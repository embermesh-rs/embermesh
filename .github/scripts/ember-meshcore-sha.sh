#!/usr/bin/env bash
# Print the full commit an ember-meshcore ref names now: a branch, a tag (a branch wins over a tag
# of the same name, as in actions/checkout) or a full commit. A release looks the ref up once and
# builds everything from the commit printed here.
#
# The commit must be part of a branch or a tag of the repository. GitHub also serves the commits of
# forks and pull requests by their hash through the parent repository, so a commit that can be
# fetched from there may be anyone's.
#
#   .github/scripts/ember-meshcore-sha.sh <ref>     (dev, v0.1.0, refs/heads/dev, refs/tags/v0.1.0 or 40 hex digits)
#
# EMBER_MESHCORE_URL: the repository (the tests set it); by default the one beside this repository's.
set -euo pipefail
ref="${1:?a branch, a tag or a full commit}"
url="${EMBER_MESHCORE_URL:-https://github.com/${GITHUB_REPOSITORY_OWNER:-embermesh-rs}/ember-meshcore}"

refuse() {
  echo "::error::$1" >&2
  exit 1
}

[[ "$ref" =~ ^[A-Za-z0-9][A-Za-z0-9._/-]*$ ]] || refuse "\"$ref\" isn't a git ref"
case "$ref" in
  refs/heads/* | refs/tags/*) names=("$ref") ;;
  refs/*) refuse "$ref is not a branch or a tag of ember-meshcore (refs/heads/... or refs/tags/...)" ;;
  *) names=("refs/heads/$ref" "refs/tags/$ref") ;;
esac

tmp="$(mktemp -d)"
trap 'rm -rf -- "$tmp"' EXIT
git init -q --bare "$tmp"
# Every branch and tag, and no other ref: a pull request's commits are only under refs/pull/.
git -C "$tmp" fetch -q --no-tags "$url" '+refs/heads/*:refs/heads/*' '+refs/tags/*:refs/tags/*' \
  || refuse "cannot fetch the branches and tags of $url"

if [[ "$ref" =~ ^[0-9a-f]{40}$ ]]; then
  object="$ref"
else
  object=""
  for name in "${names[@]}"; do
    # The exact name: rev-parse would also try others.
    object="$(git -C "$tmp" show-ref --verify --hash "$name" 2> /dev/null)" && break
  done
  [ -n "$object" ] || refuse "ember-meshcore has no branch or tag $ref (a commit needs all 40 hex digits)"
fi
# An annotated tag stands for the commit it points to.
if ! sha="$(git -C "$tmp" rev-parse -q --verify "$object^{commit}")" \
  || [ -z "$(git -C "$tmp" for-each-ref --count=1 --contains "$sha" refs/heads refs/tags)" ]; then
  refuse "no branch or tag of ember-meshcore has the commit $ref: mistyped, or a commit of a fork or an unmerged pull request, which a release does not take"
fi
printf '%s\n' "$sha"
