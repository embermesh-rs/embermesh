#!/usr/bin/env bash
# The hashes of the files that one job hands to another in an artifact. Any job of a run can replace
# another job's artifact, but not its outputs. So the job that makes the files lists their hashes in
# an output, and the job that downloads them checks them against it before it uses one.
#
#   artifact-hashes.sh list <output> <file>... >> "$GITHUB_OUTPUT"
#       Sets <output> to a line "<sha256>  <name>" for each file (the name without its directory).
#   artifact-hashes.sh check <dir> <<< "$LIST"
#       Fails unless <dir> holds exactly the files of the list, unchanged: no list, a file that is
#       changed, missing, extra or a link, a directory and an odd name are all errors.
#
# Run it from a checkout, or from an artifact that was itself checked against an output: a script
# that another job could replace proves nothing.
set -euo pipefail
export LC_ALL=C

fail() {
  echo "::error::artifact-hashes: $*" >&2
  exit 1
}

# Checks `lines`, a list, and sets `names` to the names in it. A name is plain: no path, no space, and
# it starts with a letter or a digit.
read_names() {
  local line twice
  names=()
  [ "${#lines[@]}" -gt 0 ] || fail "there is no list of files"
  for line in "${lines[@]}"; do
    [ -n "$line" ] || fail "a list of files is empty: the job that made the files gave no hashes"
    [[ "$line" =~ ^[0-9a-f]{64}\ \ ([A-Za-z0-9][A-Za-z0-9._-]*)$ ]] || fail "not a hash and a plain file name: $line"
    names+=("${BASH_REMATCH[1]}")
  done
  twice="$(printf '%s\n' "${names[@]}" | sort | uniq -d)"
  [ -z "$twice" ] || fail "listed twice: $twice"
}

case "${1:-}" in
  list)
    output="${2:?the name of the output}"
    lines=()
    for file in "${@:3}"; do
      { [ -f "$file" ] && [ ! -L "$file" ]; } || fail "$file is missing or not a regular file"
      sum="$(sha256sum < "$file")"
      lines+=("${sum%% *}  ${file##*/}")
    done
    read_names
    printf '%s\n' "$output<<END" "${lines[@]}" END
    ;;
  check)
    dir="${2:?the directory}"
    mapfile -t lines
    read_names
    { [ -d "$dir" ] && [ ! -L "$dir" ]; } || fail "$dir is missing or not a directory"
    # Everything in the directory with its type: f is a regular file, l a link, d a directory.
    want="$(printf 'f %s\n' "${names[@]}" | sort)"
    have="$(find "$dir" -mindepth 1 -printf '%y %P\n' | sort)"
    if [ "$have" != "$want" ]; then
      diff <(echo "$want") <(echo "$have") >&2 || true
      fail "$dir does not hold exactly the listed files (< listed, > there)"
    fi
    cd -- "$dir"
    printf '%s\n' "${lines[@]}" | sha256sum --check --strict --quiet || fail "a file in $dir is not the one listed"
    echo "$dir: ${#lines[@]} files, all as listed"
    ;;
  *) fail "usage: artifact-hashes.sh list <output> <file>... | check <dir>" ;;
esac
