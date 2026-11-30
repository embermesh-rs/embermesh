# AGENTS.md

Rules for AI coding agents and human contributors in `embermesh`, the Rust firmware for MeshCore
nodes (nRF52840 and nRF54L15). Each rule is meant to be checkable. The reason follows where it is
not obvious.

## Layout

- Check out `ember-meshcore` beside this repo: `<workspace>/embermesh` and `<workspace>/ember-meshcore`.
  The crates depend on `../../ember-meshcore`. CI uses the ref in `.github/ember-meshcore-ref`.
- Root workspace (stable Rust): `embermesh`, `em-radio`, `em-app`, `em-host`, `em-conformance`, `xtask`.
- `fw-nrf/` is a separate workspace on the nightly pinned in `fw-nrf/rust-toolchain.toml`. Run
  firmware `cargo` commands from `fw-nrf/`, host commands from the repo root. Reason: `fw-nrf/.cargo`
  sets the thumb target and nightly flags, so a host `cargo test` there fails.
- `vendor/` holds patched third-party crates. `docs/` holds the user documentation.

## Build and flash

Use `cargo xtask`. Do not hand-roll builds or UF2 copies.

```sh
cargo xtask list                                  # the image table
cargo xtask build <board> <role> [--dev]          # one image; --dev is nRF54L15 only
cargo xtask build all                             # every shipped image, with size gates
cargo xtask flash <board> <role> --serial <SERIAL>
```

- Boards: `xiao-nrf52840` (`xiao`), `heltec-t1` (`t1`), `rak3401-1w` (`rak`), `lilygo-techo`
  (`techo`), `xiao-nrf54l15` (`xiao54`). Roles: `companion`, `repeater`, `room-server`, `sensor`,
  `kiss`; `bringup` and `p256-selftest` are debug-only and never shipped.
- Output goes to `fw-nrf/out/`. Details: `docs/building.md`, `docs/flashing.md`.
- On nRF52840, `--serial` is required. Never guess the board: several boards share one flash base,
  so an image for the wrong board passes every check. Ask which board and serial.
- On nRF54L15, `--serial` is an optional probe selector (`VID:PID:SERIAL`).
- Host crates build on stable. Firmware builds on the pinned nightly. Do not change the pin
  without building all images.

## Gates before every commit

Run these from the repo root. They are the CI commands. All must pass.

```sh
cargo fmt --all --check
cargo clippy --locked --workspace --all-targets --all-features -- -D warnings
cargo test --locked --workspace
cargo test --locked --manifest-path fw-nrf/host-tests/Cargo.toml --target x86_64-unknown-linux-gnu
cargo test --locked --manifest-path fw-nrf/tools/p256-vectors/Cargo.toml --target x86_64-unknown-linux-gnu
python3 -I fw-nrf/tools/tests/test_tools.py
cargo xtask build all 2>&1 | tee /tmp/xtask.log; ! grep WARN /tmp/xtask.log
```

When you touch `fw-nrf/`, also run clippy there, once per chip (CI: `.github/workflows/firmware.yml`):

```sh
cd fw-nrf
cargo clippy --locked --lib --bins -- -D warnings
cargo clippy --locked --lib --bins --features p256-selftest -- -D warnings
cargo clippy --locked --lib --bins --target thumbv8m.main-none-eabihf --no-default-features \
  --features nrf54l15,uart-companion,debug-awake -- -D warnings
cargo clippy --locked --lib --bins --target thumbv8m.main-none-eabihf --no-default-features \
  --features nrf54l15,p256-selftest -- -D warnings
cargo clippy --locked --lib --bins --target thumbv8m.main-none-eabihf --no-default-features \
  --features nrf54l15,uart-companion,debug-awake,rtt,hang-test -- -D warnings
```

`xtask` exits 0 on a size warning. CI fails on any `WARN` line, so you must check for it.

## Commits

- Conventional Commits: `type(scope)!: subject`. Imperative subject, no trailing period.
- Types: `feat`, `fix`, `docs`, `style`, `refactor`, `perf`, `test`, `build`, `ci`, `chore`, `revert`.
- Example scopes: `xtask`, `fw-nrf`, `em-radio`, `em-app`, `em-host`, `em-conformance`, `cli`,
  `prefs`, `ble`, `vendor`, `docs`, `release`.
- A breaking change has `!` after the scope and a `BREAKING CHANGE:` footer that says what breaks and
  what to do. Release notes are generated from commit messages.
- Commits are signed. Do not use `--no-gpg-sign` or `-c commit.gpgsign=false`.
- Do not commit unless asked. Do not push, tag or force-push.

## Branches and releases

- Work on `dev`. `main` holds releases.
- Pre-releases run from `dev`: Actions, Prerelease, Run workflow. It tags `v<version>-rc.<n>`; the
  Release workflow then builds and publishes a GitHub pre-release. Do not create release tags by hand.
- Firmware version: `<upstream MeshCore version>.<EmberMesh revision>`, for example `1.18.0.1`,
  defined once in `embermesh/src/version.rs`. Bump it there only. The tag must match it.
- Cargo package versions stay three-part (`0.1.0`).

## Compatibility

The firmware stays compatible with ZephCore and upstream MeshCore. Do not change any of these:

- the on-air protocol and the companion (phone app) protocol;
- CLI replies, byte for byte;
- `prefs.json` and the on-flash files (identity, contacts, channels, bonds).

Reason: a node must be upgradeable from ZephCore in place, and put back.

- Every deliberate difference goes in `docs/differences.md`, in the same commit.
- Conformance vectors in `../ember-meshcore/vectors` come only from the C++ oracles. Never edit a
  vector to make a test pass: a failing test has found a divergence. Fix the Rust code, or record
  the difference.
- Upstream MeshCore and ZephCore trees are read-only references. Do not edit them.

## Image size

- When you add a feature, compare image sizes against ZephCore and upstream MeshCore.
- MeshCore's nRF52 images exclude its separate SoftDevice (about 148 KiB). Add it before comparing.
- Close gaps where you can without cutting features.
- Size gates (warn targets per image, fail limits, free RAM) live in `xtask/src/table.rs`. Change a
  target there and say why in the commit message. Do not raise a target to silence a warning.
- `fw-nrf/tools/size_report.py <elf>` lists the largest contributors.

## Vendored crates

- Each local change to a crate in `vendor/` is listed in that crate's `PATCHES.md` and in
  `vendor/VENDOR.md`, in the same commit.
- Keep patches small. Report a patch upstream when it fixes a bug there.

## Hardware safety

A mistake here can brick a board or flash someone else's.

- Address boards only by `/dev/serial/by-id/*<SERIAL>*`. Never use `/dev/ttyACMn`. Ports renumber,
  and the wrong board has been flashed this way.
- Only one process may read a serial port at a time. Stop any monitor before you flash or test.
- Never write the nRF UICR. It can lock a chip permanently.
- On nRF54L15, use only `cargo xtask {backup,flash,restore,recover} xiao54` or the scripts
  `fw-nrf/tools/nrf54-*.sh`. Back up with `cargo xtask backup xiao54 <dir>` (`nrf54-backup.sh`) before any
  erase. `cargo xtask recover xiao54 <dir>` (`nrf54-recover.sh`) is the only tool that erases the whole chip;
  `restore` puts the backup's `full.bin` back without an erase. Backups from the scripts have no
  `board.txt` and count as legacy xiao54 backups; xtask and the scripts refuse a `board.txt` for any other board.
- The nRF54 tools default to the maintainers' probe. That is the default, overridable with
  `NRF54_PROBE`. Set `NRF54_PROBE` to your own probe; do not edit the scripts or the xtask code.
- Do not erase the whole chip on nRF52840. The firmware keeps identity, prefs and bonds outside the app area.
- Never print keys, PINs or message contents in logs, test output or commit messages. Backup files
  hold private keys: keep them out of git.

## Radio testing

- Do not hard-code a channel in code, scripts or docs you write.
- Before any test transmission, ask the user for a test channel that is legal in their region and
  separate from their live mesh: frequency, bandwidth, SF and CR.
- After every radio change, reboot the node and check `get radio.active` shows `tx_enabled=1 (open)`.
- Respect each board's TX power cap. The RAK3401 1 W board is capped at 22 dBm.
- Never drive a node you were not told to use.

## Shell

- Run scripts under bash: `bash --noprofile --norc <script>`. Not an interactive shell with aliases
  (an `ls` alias that hangs has stalled agent shells).
- Never use `pgrep -f <pattern>` where the pattern also matches the waiting command: it never ends.
  Wait on a PID instead (`wait <pid>` or `kill -0 <pid>`).

## Code comments

- Say what the code does and why, in plain words.
- Do not refer to internal planning documents, phase names or decision numbers.
- Keep user-facing text (docs, CLI replies) free of private data: serial numbers, addresses, names.

## Review

Crypto, pairing, the RNG, and flash tooling (`xtask/src/flash.rs`, `fw-nrf/tools/`) need a review
before merge. Say so in the PR and do not self-merge.
