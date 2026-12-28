#!/usr/bin/env bash
# Check that a final release's tag is what the Prerelease workflow makes: a commit of its own, on top
# of a commit of the release branch that passed CI and Firmware (check-ci-green.sh), that changes
# nothing but .github/ember-meshcore-ref and names the ember-meshcore commit the branch named already.
# So a final has only code that CI tested, also when its tag was pushed by hand.
#
# This stops a mistake, not an attack: a tag brings its own copy of this script and of release.yml.
# Who may push `v*` tags, and the reviewers of the `release` environment, are settings on GitHub.
#
#   GH_TOKEN=... GITHUB_REPOSITORY=<owner/name> .github/scripts/check-final-tag.sh <release branch>
#   (on the tag, in a clone with all branches and their history; the token only needs `actions: read`)
set -euo pipefail
branch="${1:?the release branch}"
here="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
file=.github/ember-meshcore-ref

refuse() {
  echo "::error::$1. Make a final release with the Prerelease workflow, not by hand" >&2
  exit 1
}

library() { # <commit>: the ember-meshcore ref its file names
  "$here/ember-meshcore-ref.sh" <(git show "$1:$file")
}

parents="$(git rev-list --parents --max-count=1 HEAD)"
read -r _ parent more <<< "$parents"
if [ -z "${parent:-}" ] || [ -n "${more:-}" ]; then
  refuse "The tagged commit is a merge or has no parent, so it is not the release commit"
fi
changed="$(git diff --name-only --no-renames "$parent" HEAD)"
if [ -n "$changed" ] && [ "$changed" != "$file" ]; then
  refuse "The tagged commit changes more than $file: $(tr '\n' ' ' <<< "$changed")"
fi
if ! git merge-base --is-ancestor "$parent" "refs/remotes/origin/$branch"; then
  refuse "The commit below the tag, $parent, is not on $branch"
fi
tested="$(library "$parent")"
if ! [[ "$tested" =~ ^[0-9a-f]{40}$ ]]; then
  refuse "$file names \"$tested\" on $branch, not the full ember-meshcore commit that CI tested"
fi
tagged="$(library HEAD)"
if [ "$tagged" != "$tested" ]; then
  refuse "The tag names ember-meshcore $tagged, but CI on $branch tested $tested"
fi
"$here/check-ci-green.sh" "$branch" "$parent"
