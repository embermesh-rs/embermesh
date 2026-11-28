#!/usr/bin/env bash
# Print the ember-meshcore ref named in .github/ember-meshcore-ref (or the file given), after
# checking that it looks like a git ref.
#
#   .github/scripts/ember-meshcore-ref.sh [file]
set -euo pipefail
file="${1:-$(dirname -- "${BASH_SOURCE[0]}")/../ember-meshcore-ref}"
ref="$(sed -e "s/[[:space:]]*$//" "$file" | grep -v -e "^#" -e "^$" | head -n1 || true)"
if ! [[ "$ref" =~ ^[A-Za-z0-9][A-Za-z0-9._/-]*$ ]]; then
  echo "::error::$file does not name a ref (got \"$ref\")" >&2
  exit 1
fi
printf "%s\n" "$ref"
