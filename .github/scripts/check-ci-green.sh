#!/usr/bin/env bash
# Check that CI and Firmware (every host test and every image) passed on a commit, for a final
# release. Looks at their newest run for that commit on the branch, started by the push or by hand;
# a pull request's run is of another commit.
#
# Both leave out a push that changes documentation alone (`paths-ignore` in ci.yml and
# firmware.yml). For such a commit the newest earlier one with a run counts, as long as nothing but
# documentation changed since.
#
#   GH_TOKEN=... GITHUB_REPOSITORY=<owner/name> .github/scripts/check-ci-green.sh <branch> [<commit, default HEAD>]
#   (in a clone with the branch's history; the token only needs `actions: read`)
set -euo pipefail
branch="${1:?a branch}"
repo="${GITHUB_REPOSITORY:?the repository, owner/name}"
head="$(git rev-parse --verify "${2:-HEAD}^{commit}")"

newest_run() { # <workflow file> <commit>: "<status> <conclusion> <url>" of its newest run, or nothing
  gh api --method GET "repos/$repo/actions/workflows/$1/runs" \
    -f head_sha="$2" -f branch="$branch" -F per_page=100 \
    --jq '[.workflow_runs[] | select(.event == "push" or .event == "workflow_dispatch")]
      | max_by(.run_number) | select(. != null) | "\(.status) \(.conclusion // "none") \(.html_url)"'
}

commits="$(git rev-list --first-parent --max-count=50 "$head")"
failed=0
for workflow in ci.yml firmware.yml; do
  run=""
  while IFS= read -r commit; do
    # What changed from it to the commit to release, without docs/ and the root *.md files. Plain
    # assignments, so that `set -e` stops the script when one fails: inside a function called with
    # `||` it would not, and a failed `git diff` would count as "only documentation changed".
    # --no-renames: a file moved into docs/ is a change to where it came from, too.
    changed="$(git diff --name-only --no-renames "$commit" "$head")"
    code="$(sed -E '\,^(docs/.+|[^/]+\.md)$,d' <<< "$changed")"
    [ -z "$code" ] || break
    run="$(newest_run "$workflow" "$commit")"
    [ -z "$run" ] || break
  done <<< "$commits"
  if [ -z "$run" ]; then
    echo "::error::$workflow has no run on $branch for $head: start it there (Actions, Run workflow) and wait for it" >&2
    failed=1
    continue
  fi
  read -r status conclusion url <<< "$run"
  if [ "$status" = completed ] && [ "$conclusion" = success ]; then
    echo "$workflow passed on $commit: $url"
  else
    echo "::error::$workflow did not pass on $commit ($status, $conclusion): $url" >&2
    failed=1
  fi
done
exit "$failed"
