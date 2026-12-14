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
  and what to do. Release notes are generated from commit messages, so write them for users.
- Commits are signed. Do not skip signing.
- Do not tag or push release tags. Pre-releases are made by the Prerelease workflow.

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
at `0.1.0`.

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

1. Create the file. Files in `docs/guides/` appear under **Get started**, and files in
   `docs/develop/` under **Develop**, with no config change. Other files in `docs/` need an entry
   in `sidebar` in `docs/site/astro.config.ts`.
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
