# Contributing

What to run before you commit, how to write the commit, how a change that spans both repositories
goes in, and how to change these docs. The rules are enforced by CI. The complete rule set for
agents and people is in [AGENTS.md](../../AGENTS.md).

## Set up

Check out both repositories side by side:

```text
<workspace>/embermesh
<workspace>/ember-meshcore
```

Toolchains and dependencies are in [building.md](../building.md). The ESP32-S3 work needs the
Espressif toolchain, and the `fw-nrf` work needs the pinned nightly. Read
[Architecture](architecture.md) for the layout.

## Gates before a commit

Run these from the repo root. They are the CI commands, and all must pass.

```sh
cargo fmt --all --check
cargo clippy --locked --workspace --all-targets --all-features -- -D warnings
cargo test --locked --workspace
cargo test --locked --manifest-path fw-nrf/host-tests/Cargo.toml --target x86_64-unknown-linux-gnu
cargo test --locked --manifest-path fw-nrf/tools/p256-vectors/Cargo.toml --target x86_64-unknown-linux-gnu
cargo test --locked --manifest-path fw-esp/host-tests/Cargo.toml
python3 -I fw-nrf/tools/tests/test_tools.py
python3 -I fw-esp/tools/hil/tdeck-ota/test_shot.py
cargo build --locked -p em-flashrules --target wasm32-unknown-unknown
cargo xtask build all 2>&1 | tee /tmp/xtask.log; ! grep WARN /tmp/xtask.log
```

`xtask` exits 0 on a size warning, so the last line checks for `WARN` yourself. CI fails on one.

If you touch `fw-nrf/`, also run clippy there once per chip. If you touch `fw-esp/`, run its
checks inside `fw-esp/`. Both lists are in [AGENTS.md](../../AGENTS.md#gates-before-every-commit).
If you have no Espressif toolchain, `cargo xtask build all --no-esp` skips the ESP32-S3 images
(see [building.md](../building.md#esp32-s3-toolchain)); CI still builds them.

If you changed the docs, run the site check too (see [Docs](#docs)).

## Commits

Use Conventional Commits: `type(scope)!: subject`. Write the subject in the imperative, with no
trailing period.

- Types: `feat`, `fix`, `docs`, `style`, `refactor`, `perf`, `test`, `build`, `ci`, `chore`,
  `revert`.
- Scopes, for example: `xtask`, `fw-nrf`, `em-radio`, `em-app`, `em-host`, `em-conformance`,
  `cli`, `prefs`, `ble`, `vendor`, `docs`, `release`.
- A breaking change has `!` after the scope and a `BREAKING CHANGE:` footer that says what breaks
  and what to do. Release notes are generated from commit messages, so write them for users. The
  notes list breaking commits first, each with the text of that footer.
- Commits are signed. Do not skip signing.
- Do not tag or push release tags. The Prerelease workflow makes them, for pre-releases and for
  final releases.

Example:

```text
fix(cli): refuse set tx above the board's ceiling

BREAKING CHANGE: ...
```

## Branches and releases

Work on `dev`. `main` holds releases. Open pull requests against `dev`.

A pre-release is made from `dev` with Actions, then Prerelease, then Run workflow. It tags
`v<version>-rc.<n>`, and the Release workflow publishes a GitHub pre-release. Do not create
release tags by hand. The version is `<upstream MeshCore version>.<EmberMesh revision>`, for
example `1.19.0.1`. It is defined once, in `embermesh/src/version.rs`. Cargo package versions stay
at `0.1.0`. The images of a pre-release also report its number, `1.19.0.1-rc.8`, which the Release
workflow takes from the tag (see [building.md](../building.md#the-version)). A tag has at most 15
characters, so after `v1.19.0.1-rc.99` raise the revision.

### Make a final release

Only a maintainer does this. A final release has the tag `v<version>`, for example `v1.19.0.1`, and
GitHub shows it as the latest release.

1. Write its summary in `docs/releases/v<version>.md` and merge it to `dev`. It is the first part of
   the release notes, so say what is new and what breaks. Without this file there is no final
   release.
2. Set the library commit. Open a small pull request to `dev` that replaces the ref in
   `.github/ember-meshcore-ref` (normally `dev`) with a full `ember-meshcore` commit, and merge it.
   CI then tests the firmware with the library that the release is built with. This command prints
   the newest commit:

   ```sh
   git ls-remote https://github.com/embermesh-rs/ember-meshcore refs/heads/dev
   ```

3. Wait until CI and Firmware have passed on the newest commit of `dev`. A commit that changes only
   documentation has no run of its own; the code commit before it counts.
4. Open Actions, then Prerelease, then Run workflow, on `dev`. Set `kind` to `final`, and type the
   version again in `confirm_final`. Leave `ember_meshcore_ref` empty. With the default,
   `pre-release`, you get a `-rc.<n>` tag.
5. When the release is published, bring `main` to the release commit. This is the commit of `dev`
   below the tag. Fast-forward `main` to it:

   ```sh
   git fetch origin --tags
   git push origin 'v<version>^:refs/heads/main'
   ```

   Or, while `dev` has nothing newer, open a pull request from `dev` to `main` and merge it with a
   merge commit. GitHub takes the front page, the "Hardware test report" form that the notes link to
   and the scheduled checks from `main`, so without this step they stay those of the release before.
6. Set `.github/ember-meshcore-ref` back to `dev` with another pull request.

The workflow stops, and makes no tag, when:

- the confirmation is not the version in `embermesh/src/version.rs`, or its tag exists already;
- CI or Firmware did not pass;
- the summary is missing;
- `.github/ember-meshcore-ref` does not name a full commit (the hash of an annotated tag is not one),
  or `ember_meshcore_ref` is not empty.

Otherwise it tags the commit and starts the Release workflow. For a final tag, that workflow checks
again that the commit below the tag is on `dev`, that CI passed on it, and that the tag changes
nothing but `.github/ember-meshcore-ref`. So a final tag made by hand is refused.

For a final release, the notes list the commits since the last published final release. The first one
has none before it, so its summary stands for the whole history. The notes of a pre-release list the
commits since the last release that was published, so nothing is lost when a candidate failed.

### When a release stops halfway

The tag stays. Do not delete it, and do not run Prerelease again for a final release: it refuses a
tag that exists.

- **The tag is there, but the Release workflow never started** (the step "Start the release"
  failed). Open Actions, then Release, then Run workflow. Under "Use workflow from", choose Tags and
  the tag.
- **A job of the Release workflow failed.** Open the run and choose "Re-run failed jobs". After more
  than a day, choose "Re-run all jobs": some files are kept for one day only.

A failed run can leave a draft release. The next run deletes that draft and makes a new one. It stops,
and changes nothing, when the release is published already, or when a person made the draft.

### The protocol library in a release

The Prerelease workflow looks up the commit that the ember-meshcore ref stands for
(`.github/ember-meshcore-ref`, or for a pre-release its `ember_meshcore_ref` input) and writes it into
the tag. The commit must be on a branch or a tag of `ember-meshcore`: a commit of a fork or of an
unmerged pull request from one is refused. Every job of
the release builds with that commit, also when you re-run a failed job. The field
`emberMeshcoreCommit` in `manifest.json` and the release notes name it.

## Test builds

To send a user the firmware of a commit that is not released, open Actions, then Test build, then Run
workflow. GitHub shows the button only when the workflow file is on the default branch, `main`, which
moves at a final release. "Use workflow from" chooses the branch whose workflow and scripts run; the
input `commit` chooses what is built.

| Input | Meaning |
|---|---|
| `commit` | A branch, a tag, or a short or full commit of this repository. Empty: the commit the workflow runs on. A commit of a fork is refused |
| `boards` | Board names or aliases from `cargo xtask list --json`, separated by spaces or commas; `all` for every one |
| `roles` | Role names, such as `companion` or `repeater`. Empty: every released role of the board |
| `ember_meshcore_ref` | Empty: the ref in `.github/ember-meshcore-ref` of the built commit |

Each board gets an artifact `embermesh-<board>-<hash>`, where `<hash>` is the short commit. It holds:

- the images, named `<bin>-<hash><suffix>`: `.uf2` and `-ota.zip` (nRF52840), `.hex` and `.elf`
  (nRF54L15), `-merged.bin` (ESP32-S3);
- `BUILD.txt`: the commits, the version and how to flash;
- `SHA256SUMS` and the licences.

Downloading an artifact needs a GitHub login, and it is deleted after 30 days. So download the zip and
send it to the tester.

The tester needs no checkout. With the [web flasher](../flashing.md#web-flasher) they choose the board,
Connect, save a backup, then on the Install tab open "Install my own EmberMesh build", then "Use a
file from my computer", and choose the `-merged.bin` (ESP32-S3), `.uf2` (nRF52840) or `.hex`
(nRF54L15). The page calls the file unverified. It keeps the identity and contacts, and refuses an
ESP32-S3 file made for another EmberMesh board. On nRF52840 the tester can instead send the
`-ota.zip` from a phone with the nRF Device Firmware Update app, unless its bootloader is GDFU
([ota.md](../ota.md)).

Limits:

- A test build is not a release. Nothing is tagged, published or signed, and it does not count for
  one.
- The node reports the plain version, such as `v1.19.0.1`, not the commit.
- ESP32-S3 images carry the release public key, so a role with OTA updates (not sensor and KISS)
  takes signed official ones later.
  There is no `.ota` file, because an unsigned one is refused: the tester flashes over USB.
- Boards with the status `unreleased`, and tool and debug images, are never built.
- A size-gate warning does not stop a test build, although CI fails on it.
- Commits from before the board table had release statuses cannot be built.

## Changes that span both repositories

A change to the protocol library can break the firmware, and the firmware depends on the library
by path. When one change touches both:

1. Open the `ember-meshcore` pull request first, against its `dev` branch. Run its gates and, if
   you touched crypto, packet or codec code, the oracle checks (see
   [Conformance vectors](#conformance-vectors)).
2. Merge it after review.
3. Open the `embermesh` pull request after that merge. CI builds against the ref in
   `.github/ember-meshcore-ref`, which is `dev` by default, so the merged library change is
   already there.
4. If you change the public API or behavior of `meshcore`, run `cargo test --locked --workspace`
   in `embermesh` before you merge the library change, because `em-conformance` replays the
   vectors into the roles.

A change merged to `ember-meshcore`'s `dev` reaches the next firmware pre-release. A change that is
not ready for that should wait.

Reviews: crypto, pairing, the RNG, and flash tooling (`xtask/src/flash.rs`, `em-flashrules/`,
`fw-nrf/tools/`) need a review before merge. Say so in the pull request, and do not merge your own.

## Conformance vectors

The golden vectors are in `ember-meshcore/vectors/`.

- Expected values come only from the C++ oracles (upstream MeshCore and ZephCore). The Rust code
  never generates them.
- Never edit a vector to make a test pass. A Rust test that disagrees with a vector has found a
  divergence. Fix the Rust code, or record a deliberate difference in
  [differences.md](../differences.md), in the same commit.
- Never hand-edit a file in `vectors/`. Regenerate with `gen-vectors` from the `ember-meshcore`
  root. This needs `g++` and the upstream, ZephCore and FluxCore trees beside the repository:

  ```sh
  CARGO_TARGET_DIR=target/w2 cargo run -p meshcore-conformance --features oracle --bin gen-vectors
  ```

  Add `-- --check` to compare without writing; it exits 1 on any difference.
- Commit regenerated vectors with the change that caused them, and say why in the message.
- Moving an oracle pin (`UPSTREAM_SHA`, `ZEPHCORE_SHA`, `FLUXCORE_SHA` in
  `.github/workflows/conformance.yml` of `ember-meshcore`) is its own commit. Say in the message
  whether any vector changed.
- Where upstream and ZephCore disagree, the vectors hold a pair. The firmware follows ZephCore. Do
  not collapse a pair into one case.
- A new suite needs a generator, its `SOURCES` list, a section in `vectors/README.md` and a replay
  test.

The format and the suites are described in `vectors/README.md` of `ember-meshcore`.

## Compatibility

Do not change the on-air protocol, the companion protocol, CLI replies (byte for byte), `prefs.json`
or the on-flash files. A node must be upgradeable from ZephCore in place, and be put back. Every
deliberate difference goes in [differences.md](../differences.md), in the same commit.

## Hardware and radio safety

A mistake here can brick a board or flash someone else's.

- Address boards by `/dev/serial/by-id/*<SERIAL>*`, never `/dev/ttyACMn`.
- Only one process may read a serial port at a time.
- Never write the nRF UICR.
- Back up before you flash a node that runs other firmware. Do not work around a refusal from the
  flash tools.
- Do not hard-code a radio channel in code, scripts or docs. Before you transmit, use a channel
  that is legal in your region and separate from a live mesh.
- After every radio change, reboot the node and check that `get radio.active` shows
  `tx_enabled=1 (open)`.
- Never print or commit keys, PINs, OTA signing keys, Wi-Fi credentials or message contents.
  Backups hold private keys. See [ota.md](../ota.md#signing-releases) for the OTA key rules.
- Do not publish the development and test images (RAK3112, RAK4631 and the LR2021 carrier).

## Docs

These pages are the Markdown files in `docs/`. The site at docs.embermesh.dev is built from them
with Astro Starlight, so a page reads well on GitHub too. A docs change goes in the same pull
request as the code it describes. User-facing text and CLI replies must not contain private
data such as serial numbers or addresses.

To add a page:

1. Create the file. Files in `docs/guides/` appear under **Get started**, files in `docs/develop/`
   under **Develop**, and files in `docs/releases/` under **Releases**, with no config change. Other
   files in `docs/` need an entry in `sidebar` in `docs/site/astro.config.ts`.
2. Name it in lower case with hyphens, for example `over-the-air.md`.
3. Start it with one `# Title`. The site uses it as the page title. No front matter is needed.
4. Link to other pages with relative links that work on GitHub, for example
   `[flashing](../flashing.md#xiao-nrf54l15-swd)`. Links to other files in the repository become
   links to GitHub. A link that leaves the repository fails the build.
5. Put images in `docs/site/public/` and use an absolute path (`![x](/a.png)`). Relative image
   paths fail the build.
6. Run the check. It builds the site and fails on any broken link or anchor:

   ```sh
   cd docs/site
   npm ci
   npm run check
   ```

To update a page, change the page that already covers the topic. Do not add a second page that
will drift from it. Check each command, flag, option and file name you write against the source.

`docs/site/README.md` describes the site, its tests and its deploy.

When you change behavior, update the pages that mention it: [cli.md](../cli.md) for a command,
[flashing.md](../flashing.md) for a board, [differences.md](../differences.md) for a difference
from ZephCore, and the README board table.

## See also

- [Architecture](architecture.md)
- [Porting to a new board](porting.md)
- [AGENTS.md](../../AGENTS.md)
