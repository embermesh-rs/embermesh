# Architecture

How the EmberMesh code is organized, and how a packet moves through a node. Read this before you
change the firmware or port a board. It assumes you can read Rust.

EmberMesh is a port of ZephCore. Roles, CLI replies, `prefs.json` and the on-flash files must stay
compatible with ZephCore, so most design choices here follow from that. The rules are in
[AGENTS.md](../../AGENTS.md#compatibility) and [differences.md](../differences.md).

## Repositories

| Repository | What it holds |
|---|---|
| `embermesh` (this one) | The firmware: roles, CLI, drivers, per-board code, build tooling, docs |
| `ember-meshcore` | The protocol library, the C++ conformance oracle and the golden vectors |

Check them out side by side (`<workspace>/embermesh` and `<workspace>/ember-meshcore`). The crates
here depend on `../../ember-meshcore` by path. See [building.md](../building.md).

## Workspaces

The repository has three Cargo workspaces, because the firmware needs different toolchains.

| Workspace | Toolchain | Run `cargo` from |
|---|---|---|
| Root | Stable Rust | The repo root |
| `fw-nrf/` | The nightly pinned in `fw-nrf/rust-toolchain.toml` | `fw-nrf/` |
| `fw-esp/` | The Espressif `esp` toolchain, from `espup` | `fw-esp/` |

Do not run a host `cargo test` inside `fw-nrf/`: its `.cargo` config sets the thumb target. Use
`cargo xtask` to build images. See [building.md](../building.md#three-toolchains).

## Crates

The layers, from the protocol up to the chip. A layer depends only on those above it.

| Crate | Layer | Notes |
|---|---|---|
| `meshcore` (package `ember-meshcore`) | Protocol: packets, crypto, routing, codecs, companion frames | In the other repository. `no_std`, no `alloc`, synchronous |
| `embermesh` | Roles, CLI, prefs, transmit guard | No hardware access. `no_std` |
| `em-radio` | Radio drivers (SX126x and LR2021) and the radio service | `no_std` |
| `em-app` | Mesh loop, companion links (USB, BLE, TCP), storage, bonds, clock, RNG | `no_std`, runs on the host in tests |
| `em-sensors` | I2C drivers for the SHTC3 and BME680 | `no_std` |
| `fw-nrf`, `fw-esp` | The chip and board code, and one binary per board and role | Separate workspaces |

Supporting crates in the root workspace:

| Crate | What it does |
|---|---|
| `xtask` | `cargo xtask`: the image table, builds, size gates, flashing, backup |
| `em-host` | Host simulator: several nodes on a PC, with a TCP companion link |
| `em-conformance` | Test-only. Replays the `ember-meshcore` vectors into the roles, CLI and prefs |
| `em-flashrules` | Rules for flashing firmware that is not EmberMesh. `no_std`, no I/O, so it builds for the web flasher |
| `em-backup`, `em-maint` | The backup file format, and the codec of the `maint` tool image |
| `em-manifest` | The signed release manifest, shared by `xtask` and the web flasher |
| `em-lua` | Runs untrusted Lua apps, so far only in the T-Deck's bench image; see [Lua apps on the T-Deck](lua-apps.md) |
| `em-appkit` | The rules for Lua apps on the T-Deck's card: description file, hash, approvals, saved data, call numbers. `no_std`, no I/O. The T-Deck's bench image lists, reads, approves and runs apps on the card with it; see [Lua apps on the T-Deck](lua-apps.md) |
| `em-web` | wasm bindings of the flash rules and backup format for the web flasher |

A colour-screen UI crate for the LilyGo T-Deck (`em-ui`) is in development on a separate branch and
is not described here yet. The screen code that exists here is in
`fw-nrf/src/chip/nrf52/` and `embermesh/src/ui.rs`.

## What a node runs

A node image is one binary for one board and one role. Each binary in `fw-nrf/src/bin/` is a few
lines that name a board type and a role and call the `firmware!` macro, for example
`fw_nrf::firmware!(fw_nrf::boards::heltec_t096::HeltecT096, Companion)`. The boards are the only
code that names a board; shared code reads a `BoardSpec` (name, radio capabilities, battery,
display, button).

On boot the firmware starts the chip, takes the board's pins, builds the radio and the storage,
boots the role from storage, and then runs the mesh loop.

## The data flow

```text
 radio  <->  em-radio  <->  role (embermesh)  <->  companion link  <->  phone / PC
                               |    |
                               |    +-- console (USB serial text CLI)
                               +------- storage (littlefs, bonds)
```

1. **Radio.** `em-radio` drives the LoRa chip. It receives frames, runs channel-activity
   detection and sends frames when the role asks.
2. **Mesh.** The role (`embermesh/src/roles/`) wraps `meshcore`'s mesh and dispatcher. It decodes a
   packet, decides to forward it, answer it or deliver it, and applies ZephCore's policy
   (`embermesh/src/policy.rs`). The transmit guard (`embermesh/src/tx_guard.rs`) refuses to send
   until a radio preset is set. See [differences.md](../differences.md#transmit-guard).
3. **Companion link.** On a companion, the app's frames reach the role through a
   `CompanionLink` (`embermesh/src/link.rs`). `em-app/src/link/` has the links: USB serial,
   BLE (`em-app/src/ble/`) and TCP. A `MultiLink` fans one companion out to several links. See
   [Writing a companion app](companion-apps.md).
4. **Storage.** The role asks for saves through effects (`embermesh/src/effects.rs`). `em-app`'s
   `LfsStore` writes them to a littlefs volume, with the BLE bonds in their own area. The layout
   matches ZephCore's, so a node can move between the two.

Roles implement the `Role` trait (`embermesh/src/role.rs`). They never touch hardware: the loop
lends a role a clock, an RNG, a link, a console, board facts and radio control for each step. This
is why the roles run unchanged on a PC.

The mesh loop is `em_app::mesh_task::run_mesh`. It boots the role and steps it on every wake
signal or role deadline. It sleeps at most 10 seconds, and the watchdog expects a heartbeat at
least that often.

## Where things live

| You want to change | Look in |
|---|---|
| A CLI command or reply | `embermesh/src/cli/`, and [cli.md](../cli.md) |
| A setting that is saved | `embermesh/src/prefs/` |
| Repeater, room, sensor, companion, KISS or observer behavior | `embermesh/src/roles/<role>/` |
| The phone-app protocol handlers | `embermesh/src/roles/companion/protocol.rs` |
| A radio driver | `em-radio/src/sx126x/`, `em-radio/src/lr2021/` |
| USB, BLE or TCP link code | `em-app/src/link/`, `em-app/src/ble/` |
| A board's pins | `fw-nrf/src/boards/`, `fw-esp/src/boards/` |
| Chip-specific code | `fw-nrf/src/chip/`, `fw-esp/src/chip/` |
| Which images exist, and their size gates | `xtask/src/table.rs` |

## Host simulation: `em-host`

`em-host` runs the repeater, companion, room server, sensor and KISS roles on a PC, with a
simulated radio, clock and RNG. The simulation is deterministic for a given seed. Its RNG is not
cryptographic, so an identity made there must never be used on a real network.

```sh
cargo run -p em-host -- --help
```

Give it a topology file (`node <name> <role> ...` lines) and a script, and it runs the nodes
together, in real time or as fast as possible (`--virtual`). `--net` gives each companion a TCP
link, so a program can talk to it as it would to a phone. See
[Writing a companion app](companion-apps.md#test-against-em-host). The scenario tests are in
`em-host/tests/`.

## Screen simulators

The T1, T-Echo and T-Echo Lite screens are drawn by host-testable code in `fw-nrf/src/pure/`. The
`render_screens` example in `fw-nrf/host-tests` draws every screen to PNG files on a PC, with the
same code the firmware runs (see [building.md](../building.md#screen-simulator)):

```sh
cargo run --manifest-path fw-nrf/host-tests/Cargo.toml --target x86_64-unknown-linux-gnu \
  --example render_screens -- out/t1
cargo run --manifest-path fw-nrf/host-tests/Cargo.toml --target x86_64-unknown-linux-gnu \
  --example render_screens --features epd -- out/techo
cargo run --manifest-path fw-nrf/host-tests/Cargo.toml --target x86_64-unknown-linux-gnu \
  --example render_screens --features epd-192x176 -- out/techo-lite
```

The embermesh.dev website uses these screenshots.

## How conformance is guaranteed

The golden vectors in `ember-meshcore/vectors/` are generated from the C++ code of upstream
MeshCore and ZephCore, compiled unmodified. The Rust code never generates them. `em-conformance`
replays them into the roles, CLI and prefs, and `ember-meshcore`'s own tests replay them into the
protocol library. A test that disagrees with a vector has found a divergence: fix the Rust code, or
record a deliberate difference in [differences.md](../differences.md). Never edit a vector.

The vectors cover packets, identity, crypto, framing, config, scenarios, prefs, the CLI, the
companion protocol, KISS, sensor, room, bridge and the observer. The format and the suites are in
`vectors/README.md` of `ember-meshcore`. Rules for changing them are in
[Contributing](contributing.md#conformance-vectors).

The vectors cannot test hardware. Radio timing, BLE behavior and flash layout are checked on real
boards, and the hardware scripts are in `tests/`.

## Next

- [Porting to a new board](porting.md)
- [Writing a companion app](companion-apps.md)
- [Contributing](contributing.md)
