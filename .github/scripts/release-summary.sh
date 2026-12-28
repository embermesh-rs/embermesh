#!/usr/bin/env bash
# Print the hand-written summary of a final release, docs/releases/<tag>.md, for the release notes.
# Fails when the file is missing or has no text: a final is not published without it. The docs site
# shows the file as a page too, so for the notes
#   - its `# Title` is dropped (the release has its own) and its headings go one level down;
#   - the wrapped lines of a paragraph are joined: GitHub shows a line end in notes as a line break;
#   - its links to other pages of docs/ (`](../flashing.md)`) become links to GitHub at the tag.
#
#   .github/scripts/release-summary.sh <tag> [<commit to read it from, default HEAD>]
set -euo pipefail
tag="${1:?a tag}"
rev="${2:-HEAD}"
file="docs/releases/$tag.md"
repo="${GITHUB_REPOSITORY:-embermesh-rs/embermesh}"
if ! text="$(git show "$rev:$file" 2> /dev/null)"; then
  echo "::error::a final release needs a hand-written summary: $file is missing in $rev" >&2
  exit 1
fi
# At least one line besides headings, blank lines and comments. Whole comments go first, over as many
# lines as they take; one that is never closed hides the rest.
bare="$(python3 -I -c 'import re, sys; sys.stdout.write(re.sub(r"(?s)<!--.*?(-->|\Z)", "", sys.stdin.read()))' <<< "$text")"
if ! grep -vqE '^[[:space:]]*(#.*)?[[:space:]]*$' <<< "$bare"; then
  echo "::error::$file has no text" >&2
  exit 1
fi
awk '
  function flush() { if (held != "") print held; held = "" }
  /^ *```/ { flush(); code = !code; print; next }
  code { print; next }
  /^# / { flush(); next }
  /^##+ / { flush(); print "#" $0; next }
  /^[[:space:]]*$/ { flush(); if (started) print ""; next }
  { started = 1 }
  # A list item, a table row and a quote each begin a line of their own.
  held != "" && !/^ *([-*+]|[0-9]+[.)]) / && !/^ *[|>]/ { sub(/^ +/, ""); held = held " " $0; next }
  { flush(); held = $0 }
  END { flush() }
' <<< "$text" | sed -e "s#](\.\./#](https://github.com/$repo/blob/$tag/docs/#g"
