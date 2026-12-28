#!/usr/bin/env bash
# Print a release's notes (Markdown) for a tag. There is no CHANGELOG.md: the commit log is the
# changelog, and a tag's notes are generated from it.
#
#   .github/scripts/release-notes.sh <tag> <boards.json> <ember-meshcore commit>   (in a clone with the tags)
#
# <boards.json> is the output of `cargo xtask list --json`: it says which boards are untested and
# which of their images are released. <ember-meshcore commit> is the one the images were built from.
#
# Every release: what it is and which commits it was built from, its files, the untested boards, how
# to flash it, and the commits since the release before, breaking ones first with what they break
# (release_changes.py).
#   - A pre-release (v1.19.0.1-rc.8) counts from the last published release before it, final or not: a
#     tag whose release failed has no notes that anyone saw. GitHub says which are published (`gh`,
#     with GH_TOKEN). Where it cannot be asked, as on a developer's machine, the notes count from the
#     tag before, and a warning says so; in GitHub Actions the script stops instead.
#   - A final release (v1.19.0.1) also starts with its hand-written summary, docs/releases/<tag>.md,
#     and fails without it (release-summary.sh), then says how to upgrade. It counts from the last
#     published final release below it; with none, the summary stands for the whole history and no
#     commit is listed. Where GitHub cannot be asked, it counts from the final tag below it, with a
#     warning; in GitHub Actions the script stops instead.
#
# GitHub refuses notes over 125,000 characters: the oldest commits that would not fit are cut, with a
# line that says how many.
set -euo pipefail
usage='usage: release-notes.sh <tag> <boards.json, the output of cargo xtask list --json> <ember-meshcore commit>'
if [ "$#" -ne 3 ]; then
  echo "::error::$usage" >&2
  exit 2
fi
tag="$1"
boards_json="$2"
library="$3"
here="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
# In bytes, so never more than 125,000 characters.
max=125000

facts="$("$here/release-tag.sh" "$tag")"
version="$(sed -n 's/^version=//p' <<< "$facts")"
prerelease="$(sed -n 's/^prerelease=//p' <<< "$facts")"
if [ ! -f "$boards_json" ]; then
  echo "::error::no boards file $boards_json ($usage)" >&2
  exit 1
fi
if ! [[ "$library" =~ ^[0-9a-f]{40}$ ]]; then
  echo "::error::\"$library\" is not a full ember-meshcore commit ($usage)" >&2
  exit 1
fi
if ! commit="$(git rev-parse -q --verify "refs/tags/$tag^{commit}")"; then
  echo "::error::no tag $tag" >&2
  exit 1
fi
# The titles of the untested boards that have at least one released image, in table order.
untested="$(jq -r '. as $d | $d.boards[] | select(.status == "untested") | select(.name as $n | any($d.images[]; .board == $n and .release)) | .title' "$boards_json")"
repo="${GITHUB_REPOSITORY:-embermesh-rs/embermesh}"
docs="https://github.com/$repo/blob/$tag/docs"
base="${version%.*}"
revision="${version##*.}"

if [ "$prerelease" = true ]; then
  summary=""
  # The tags before this one, newest first by tag date.
  before="$(git tag -l 'v*' --sort=-creatordate | awk -v t="$tag" 'found { print } $0 == t { found = 1 }')"
else
  summary="$("$here/release-summary.sh" "$tag" "refs/tags/$tag")"
  # The final tags below this one, by version: a fix for an older version may be tagged later.
  before="$(git tag -l 'v*' --sort=-version:refname | awk -v t="$tag" 'found && /^v[0-9]+\.[0-9]+\.[0-9]+\.[0-9]+$/ { print } $0 == t { found = 1 }')"
fi
if [ -z "$before" ]; then
  prev=""
elif published="$(gh api --paginate "repos/$repo/releases?per_page=100" --jq '.[] | select(.draft | not) | .tag_name')"; then
  prev="$(awk 'NR == FNR { published[$0]; next } $0 in published { print; exit }' <(printf '%s\n' "$published") - <<< "$before")"
elif [ "${GITHUB_ACTIONS:-}" = true ]; then
  echo "::error::cannot read the releases of $repo, so not which one the notes of $tag count from: run this job again" >&2
  exit 1
else
  prev="${before%%$'\n'*}"
  echo "::warning::cannot read the releases of $repo: the notes of $tag count from the tag before it ($prev), published or not" >&2
fi

# How to upgrade, for a final release. Every line is from docs/: change it there first.
upgrade() {
  cat <<NOTES
### Upgrade

1. **Back up the node first.** A backup holds its identity, settings and contacts, and it is the way back. Use the [web flasher](https://flasher.embermesh.dev/) or \`cargo xtask backup\` ([nRF52840]($docs/flashing.md#nrf52840-backup-restore-and-recover), [nRF54L15]($docs/flashing.md#1-back-up), [ESP32-S3]($docs/flashing.md#esp32-s3-backup-restore-and-recover)). A backup holds the node's private key: keep it to yourself.
2. **Coming from ZephCore?** Read [Migrating from ZephCore]($docs/migrating-from-zephcore.md) before you flash. The node keeps its identity, settings and contacts, but:
   - A KISS modem gets a new key: its host sees another public key after the upgrade.
   - EmberMesh refuses an empty admin password. Set a real one on every repeater, room server and sensor first.
   - A node refuses remote admin commands from a device whose clock is more than an hour behind its own. Sync the clock of the device you administer from first.
   - Bluetooth pairings do not carry over. Forget the node on the phone, then pair it again.
3. **Check the exact name of your board.** Some boards look alike, and an image for the wrong board drives the wrong pins:
   - RAK3401 and RAK4631: the stock bootloader calls both the same.
   - RAK WisMesh Tag: its drive is labelled \`RAK4631\`. Never flash a \`rak4631\` image on it.
   - Seeed XIAO nRF52840 and SenseCAP Solar Node P1: some Solar Nodes have the XIAO's bootloader.
   - Heltec T1 and T096: a bootloader that only says "Heltec" fits both names.
   - Elecrow ThinkNode M1 and M3: the stock drive label is \`ELECROWBOOT\` on both.
   - LilyGo T-Echo and T-Echo Lite: the Lite is another board, with other pins and another screen.
   - Heltec WiFi LoRa 32 V4 and V4-R8: never put the image of one on the other.
   - Not supported: the Seeed Wio Tracker L1 1W (the L1 and L1 Pro are) and the LilyGo T-Beam Supreme with an LR1121.
4. **Flash it.** For the nRF boards see Flashing below. For an ESP32-S3 board:
   - It runs EmberMesh as a companion, repeater or room server: send \`start ota\`, join the WiFi network \`EmberMesh-OTA\`, open <http://192.168.100.1/update> and upload the \`.ota\` file of your board and role ([steps]($docs/ota.md#esp32-s3-boards-wifi-hotspot)).
   - It runs an uplink or observer image: \`start ota\` opens the same page at the node's address on your WiFi network ([uplink]($docs/ota.md#uplink-images), [observer]($docs/ota.md#observer)). The T-Deck updates from its [Firmware update app]($docs/ota.md#lilygo-t-deck).
   - It runs a sensor or KISS modem image, or other firmware: flash it over USB, with the web flasher if it lists your board, or with [\`cargo xtask flash\`]($docs/flashing.md#esp32-s3-xiao-esp32-s3-and-rak3112). If the computer does not see the board, hold BOOT while you plug it in.
5. **A new node does not transmit** until you set a radio preset ([After flashing]($docs/flashing.md#after-flashing)). An upgraded node keeps its own.

NOTES
  if [ "$tag" = v1.19.0.1 ]; then
    # Only this version: these candidates report the version of the final.
    printf '**On v1.19.0.1-rc.1 to rc.7?** Your node already reports version 1.19.0.1, so nothing tells you about this release. Install it anyway: it has fixes that the candidates lack.\n\n'
  fi
}

# Everything but the list of commits.
notes() {
  if [ "$prerelease" = true ]; then
    printf '**This is a pre-release.** It is a test build of EmberMesh v%s: it may have bugs, and some boards have had little hardware testing. Back up a node before you flash it. A node that runs it reports version %s.\n\n' "$version" "${tag#v}"
  fi
  cat <<NOTES
EmberMesh v$version: MeshCore $base, EmberMesh revision $revision.

Built from embermesh [\`$commit\`](https://github.com/$repo/commit/$commit) and ember-meshcore [\`$library\`](https://github.com/${repo%%/*}/ember-meshcore/commit/$library).

NOTES
  if [ "$prerelease" = false ]; then
    printf '%s\n\n' "$summary"
    upgrade
  fi
  cat <<NOTES
### Files

- \`<board>_<role>-$tag.uf2\`: nRF52840 images for the Seeed XIAO nRF52840, Heltec T1, Heltec T096, LilyGo T-Echo, RAK3401 1 W, RAK4631 WisBlock, Seeed T1000-E, Seeed SenseCAP Solar Node P1, Heltec T114, Seeed Wio Tracker L1, RAK WisMesh Tag, Elecrow ThinkNode M3, Elecrow ThinkNode M1 and LilyGo T-Echo Lite, in the roles repeater, companion, room_server, sensor and kiss (the RAK3401 and the T1000-E have repeater and companion).
- \`<board>_<role>-$tag-ota.zip\`: the same nRF52840 images as DFU packages, for a phone with the nRF Device Firmware Update app.
- \`xiao_esp32s3_<role>-$tag-merged.bin\`: Seeed XIAO ESP32-S3 images (companion, repeater, room_server, repeater_uplink, room_server_uplink, sensor, kiss, observer) for a first flash over USB; \`xiao_esp32s3_<role>-$tag.ota\`: the signed packages of the companion, repeater, room_server, repeater_uplink, room_server_uplink and observer, for the WiFi update page.
- \`lilygo_tbeam_1w_*\` and \`lilygo_tdeck_*\`: the same kinds of files for the LilyGo T-Beam 1W and the LilyGo T-Deck (companion only).
- \`rak3112_*\`: the same kinds of files for the RAK3112, \`station_g2_*\` for the B&Q Station G2 (the same kinds of files as the RAK3112), \`heltec_v3_*\`, \`heltec_v4_*\`, \`heltec_v4r8_*\` and \`lilygo_tbeam_supreme_*\` for the Heltec WiFi LoRa 32 V3, V4 and V4-R8 and the LilyGo T-Beam Supreme with the SX1262 (companion, repeater, room_server, sensor, kiss, observer; no uplink images; \`.ota\` for the companion, repeater, room_server and observer), \`seeed_sensecap_solar_*\` for the Seeed SenseCAP Solar Node P1 \`heltec_t114_*\` for the Heltec T114 (headless), \`seeed_wio_tracker_l1_*\` for the Seeed Wio Tracker L1 (headless; not the L1 1W), \`rak_wismesh_tag_*\` for the RAK WisMesh Tag, \`elecrow_thinknode_m3_*\` for the Elecrow ThinkNode M3 (no screen), \`elecrow_thinknode_m1_*\` for the Elecrow ThinkNode M1 and \`lilygo_techo_lite_*\` for the LilyGo T-Echo Lite (not the T-Echo): untested boards, see below.
- \`xiao_nrf54l15_<role>-$tag.hex\` and \`.elf\`: Seeed XIAO nRF54L15 images. They are flashed over SWD with \`probe-rs\`; the flash tool takes the \`.elf\`.
- \`embermesh-nrf54-tools-$tag.tar.gz\`: the nRF54L15 backup, flash and recovery tools (\`tools/\`).
- \`LICENSE\` and \`THIRD_PARTY_NOTICES.txt\`: EmberMesh's licence (MIT), and the licences of the third-party software in the images and tools. The nRF52840 and nRF54L15 images contain binary libraries of Nordic Semiconductor, which may only be used with Nordic's chips.
- \`LICENSE-lua.txt\`: the licence of Lua (MIT, Copyright (C) 1994-2026 Lua.org, PUC-Rio). The LilyGo T-Deck images contain a modified Lua 5.4.9, which runs the apps on the microSD card.
- \`SHA256SUMS\`: checksums of all of the above.

Debug-only images (bring-up, the P-256 self-test and the \`-dev\` builds) are not published.

NOTES
  if [ -n "$untested" ]; then
    printf '### Untested boards\n\n'
    printf 'These boards are new: they have not been tested on hardware, or not soaked yet. Expect bugs, and please report what you find with a [hardware test report](https://github.com/%s/issues/new?template=hardware-test-report.yml), whether it works or not.\n\n' "$repo"
    printf '%s\n' "$untested" | while IFS= read -r title; do printf -- '- %s\n' "$title"; done
    printf '\n'
  fi
  cat <<NOTES
### Flashing

Follow [docs/flashing.md](https://github.com/$repo/blob/$tag/docs/flashing.md).

- **nRF52840:** enter the UF2 bootloader (double-tap reset) and copy your board's \`.uf2\` to the drive that appears.
- **nRF54L15:** unpack the tools, back the board up first, then run \`bash --noprofile --norc tools/nrf54-flash.sh xiao_nrf54l15_repeater-$tag.elf\` with \`probe-rs\` installed.
- Check a download: \`sha256sum -c --ignore-missing SHA256SUMS\`.

NOTES
}

text="$(notes)"
if [ "$prerelease" = true ] || [ -n "$prev" ]; then
  if [ -n "$prev" ]; then
    compare="https://github.com/$repo/compare/$prev...$tag"
    since="Since $prev ([compare]($compare)):"
    range="$prev..$tag"
  else
    compare=""
    since="No release was published before this one. Its commits:"
    range="$tag"
  fi
  text+=$'\n\n### Changes\n\n'"$since"$'\n\n'
  used="$(printf '%s\n' "$text" | wc -c)"
  text+="$(python3 -I "$here/release_changes.py" "$range" "$((max - used))" "$compare")"
fi
if [ "$(printf '%s\n' "$text" | wc -c)" -gt "$max" ]; then
  echo "::error::the notes of $tag are longer than GitHub takes ($max): shorten docs/releases/$tag.md" >&2
  exit 1
fi
printf '%s\n' "$text"
