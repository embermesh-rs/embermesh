#!/bin/bash
# Usage: run.sh gen > vectors.json   |   run.sh verify < lines
# Runs the script inside the pinned upstream image (needs docker and embermesh-hil-meshcore-auth:dev,
# built by hil-brokers/setup.sh).
set -euo pipefail
here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
mode=${1:?gen|verify}
# The script is bind-mounted into /app so its ESM imports resolve against the image's node_modules.
docker run --rm -i -v "$here/$mode.mjs:/app/$mode.mjs:ro" --entrypoint node \
  embermesh-hil-meshcore-auth:dev "/app/$mode.mjs"
