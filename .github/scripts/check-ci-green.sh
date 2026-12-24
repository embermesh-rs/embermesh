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

# Every commit that differs from <commit> in documentation alone, newest first: back to the first
# commit that changes more, however far that is. No docs/ and no root *.md files count. Plain
# assignments, so that `set -e` stops the script when one fails: inside a function called with `||` it
# would not, and a failed `git diff` would count as "only documentation changed".
history="$(git rev-list --first-parent "$head")"
commits=""
while IFS= read -r commit; do
  # --no-renames: a file moved into docs/ is a change to where it came from, too.
  changed="$(git diff --name-only --no-renames "$commit" "$head")"
  code="$(sed -E '\,^(docs/.+|[^/]+\.md)$,d' <<< "$changed")"
  [ -z "$code" ] || break
  commits+="$commit"$'\n'
done <<< "$history"

failed=0
for workflow in ci.yml firmware.yml; do
  # The branch's runs, 100 to a call and newest first, until a page has one of these commits: mostly
  # one call, however many commits there are. The newest of them with a run decides, passed or not.
  run=""
  page=1
  while true; do
    runs="$(gh api --method GET "repos/$repo/actions/workflows/$workflow/runs" \
      -f branch="$branch" -F per_page=100 -F page="$page" \
      --jq '.workflow_runs[] | "\(.head_sha) \(.run_number) \(.event) \(.status) \(.conclusion // "none") \(.html_url)"')"
    # "<commit> <status> <conclusion> <url>" of the newest run of the newest commit that has one.
    run="$(awk 'NR == FNR { if (($3 == "push" || $3 == "workflow_dispatch") && (!($1 in n) || $2 + 0 > n[$1])) {
        n[$1] = $2 + 0; found[$1] = $1 " " $4 " " $5 " " $6 }; next }
      $1 in found { print found[$1]; exit }' <(printf '%s\n' "$runs") - <<< "$commits")"
    [ -z "$run" ] || break
    # A page that is not full is the last one.
    [ "$(grep -c . <<< "$runs" || true)" -eq 100 ] || break
    page=$((page + 1))
  done
  if [ -z "$run" ]; then
    echo "::error::$workflow has no run on $branch for $head: start it there (Actions, Run workflow) and wait for it" >&2
    failed=1
    continue
  fi
  read -r commit status conclusion url <<< "$run"
  if [ "$status" = completed ] && [ "$conclusion" = success ]; then
    echo "$workflow passed on $commit: $url"
  else
    echo "::error::$workflow did not pass on $commit ($status, $conclusion): $url" >&2
    failed=1
  fi
done
exit "$failed"
