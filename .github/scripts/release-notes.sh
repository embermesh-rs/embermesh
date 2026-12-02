#!/usr/bin/env bash
# Print a release's notes (Markdown) for a tag: what it is, what it contains, how to flash it, and
# the commits since the previous tag. There is no CHANGELOG.md: the commit log is the changelog,
# and a tag's notes are generated from it.
#
#   .github/scripts/release-notes.sh <tag>      (run in a clone with the tags)
set -euo pipefail
tag="${1:?usage: release-notes.sh <tag>}"
repo="${GITHUB_REPOSITORY:-embermesh-rs/embermesh}"
if ! git rev-parse -q --verify "refs/tags/$tag" > /dev/null; then
  echo "::error::no tag $tag" >&2
  exit 1
fi
version="${tag#v}"
version="${version%%-*}"
base="${version%.*}"
revision="${version##*.}"

# The tag before this one (newest first by tag date), if any.
prev="$(git tag -l 'v*' --sort=-creatordate | awk -v t="$tag" 'found { print; exit } $0 == t { found = 1 }')"

if [[ "$tag" == *-* ]]; then
  printf '**This is a pre-release.** It is a test build of EmberMesh v%s: it may have bugs, and some boards have had little hardware testing. Back up a node before you flash it.\n\n' "$version"
fi
printf 'EmberMesh v%s: MeshCore %s, EmberMesh revision %s.\n\n' "$version" "$base" "$revision"
cat <<NOTES
### Files

- \`<board>_<role>.uf2\`: nRF52840 images for the Seeed XIAO nRF52840, Heltec T1, LilyGo T-Echo and RAK3401 1 W, in the roles repeater, companion, room_server, sensor and kiss (the RAK3401 has repeater and companion).
- \`<board>_<role>-ota.zip\`: the same nRF52840 images as DFU packages, for a phone with the nRF Device Firmware Update app.
- \`xiao_esp32s3_<role>-merged.bin\`: Seeed XIAO ESP32-S3 images (companion, repeater, room_server, repeater_uplink, room_server_uplink, sensor, kiss) for a first flash over USB; \`xiao_esp32s3_<role>.ota\`: the signed packages of the companion, repeater, room_server, repeater_uplink and room_server_uplink, for the WiFi update page. The \`_uplink\` images are the repeater and room server with the MQTT broker uplink; an update package of either image installs over the other.
- \`xiao_nrf54l15_<role>.hex\` and \`.elf\`: Seeed XIAO nRF54L15 images. They are flashed over SWD with \`probe-rs\`; the flash tool takes the \`.elf\`.
- \`embermesh-nrf54-tools-$tag.tar.gz\`: the nRF54L15 backup, flash and recovery tools (\`tools/\`).
- \`SHA256SUMS\`: checksums of all of the above.

Debug-only images (bring-up, the P-256 self-test and the \`-dev\` builds) are not published.

### Flashing

Follow [docs/flashing.md](https://github.com/$repo/blob/$tag/docs/flashing.md).

- **nRF52840:** enter the UF2 bootloader (double-tap reset) and copy your board's \`.uf2\` to the drive that appears.
- **nRF54L15:** unpack the tools, back the board up first, then run \`bash --noprofile --norc tools/nrf54-flash.sh xiao_nrf54l15_repeater.elf\` with \`probe-rs\` installed.
- Check a download: \`sha256sum -c --ignore-missing SHA256SUMS\`.

NOTES
printf '### Changes\n\n'
if [ -n "$prev" ]; then
  printf 'Since %s ([compare](https://github.com/%s/compare/%s...%s)):\n\n' "$prev" "$repo" "$prev" "$tag"
  range="$prev..$tag"
else
  printf 'This is the first tag. The newest commits:\n\n'
  range="$tag"
fi
# The commits the Prerelease workflow makes are noise.
log="$(git log --no-merges --max-count=100 --pretty='format:- %s (%h)' "$range" | grep -v -e '^- chore(release)' || true)"
if [ -z "$log" ]; then
  log="- No changes since ${prev:-the start}."
fi
printf '%s\n' "$log"
