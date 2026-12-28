#!/usr/bin/env bash
# Print the commit a test build is made from (.github/workflows/test-build.yml), in a clone with
# every branch and tag (actions/checkout, fetch-depth: 0):
#
#   .github/scripts/test-build-commit.sh [<branch, tag, or short or full commit>]   (empty: HEAD)
#
# Prints sha=<40 hex>, short=<at least 7 hex> and epoch=<commit time>, for $GITHUB_OUTPUT. A branch
# wins over a tag of the same name, and a name over a commit hash. The commit must be part of a
# branch or a tag of this repository: GitHub also serves the commits of forks and pull requests by
# their hash, and those are not built.
set -euo pipefail
want="${1:-}"

refuse() {
  echo "::error::$1" >&2
  exit 1
}

# 0 and the commit of the ref, if there is one of exactly that name.
commit_of() {
  local object
  object="$(git show-ref --verify --hash "$1" 2> /dev/null)" && git rev-parse -q --verify "$object^{commit}"
}

sha=""
if [ -z "$want" ]; then
  sha="$(git rev-parse --verify 'HEAD^{commit}')"
else
  [[ "$want" =~ ^[A-Za-z0-9][A-Za-z0-9._/-]*$ ]] || refuse "\"$want\" isn't a branch, a tag or a commit"
  case "$want" in
    refs/heads/*) names=("refs/remotes/origin/${want#refs/heads/}") ;;
    refs/tags/*) names=("$want") ;;
    refs/*) refuse "$want is not a branch or a tag (refs/heads/... or refs/tags/...)" ;;
    *) names=("refs/remotes/origin/$want" "refs/tags/$want") ;;
  esac
  for name in "${names[@]}"; do
    sha="$(commit_of "$name")" && break
  done
  if [ -z "$sha" ]; then
    [[ "$want" =~ ^[0-9a-fA-F]{4,40}$ ]] || refuse "there is no branch or tag $want"
    # Every object that starts so, of which only the commits count.
    commits=()
    while read -r object; do
      [ "$(git cat-file -t "$object")" != commit ] || commits+=("$object")
    done < <(git rev-parse --disambiguate="${want,,}")
    [ "${#commits[@]}" -le 1 ] || refuse "$want is ambiguous (${commits[*]}): give more digits"
    [ "${#commits[@]}" -eq 1 ] ||
      refuse "no branch or tag has a commit $want: mistyped, not pushed, or a commit of a fork or an unmerged pull request from one, which is not built"
    sha="${commits[0]}"
  fi
fi
[ -n "$(git for-each-ref --count=1 --contains "$sha" refs/remotes/origin refs/tags)" ] ||
  refuse "no branch or tag of this repository has the commit $sha: not built"
printf 'sha=%s\nshort=%s\nepoch=%s\n' "$sha" "$(git rev-parse --short=7 "$sha")" "$(git log -1 --format=%ct "$sha")"
