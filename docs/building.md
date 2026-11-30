# Building

How to build the EmberMesh firmware images and run the host tests. If you only want to install a
prebuilt image, go to [flashing.md](flashing.md).

## What you need

| Need | For | Notes |
|---|---|---|
| `rustup` | everything | The repo pins its own toolchains; rustup installs them on first use. |
| Stable Rust (from `rust-toolchain.toml` at the repo root) | host crates, host tests, CI lints | MSRV is 1.97. The root file also lists the two thumb targets. |
| Pinned nightly `nightly-2026-10-15` (from `fw-nrf/rust-toolchain.toml`) | firmware images | Components: `rust-src`, `llvm-tools`, `rustfmt`, `clippy`; target `thumbv7em-none-eabihf`. |
| `clang` | firmware images | The firmware links littlefs (C code). `vendor/cshim/clang-thumb` wraps clang with shim headers because no ARM libc is installed. |
| `python3` | `cargo xtask` | Runs `uf2conv.py`, `check_uf2.py` and, for nRF54L15, `elf-guard.py`. |
| `bash` | the `tools/nrf54-*.sh` fallback scripts | Not needed by `cargo xtask`. |

### Directory layout

The firmware reaches the MeshCore library (and its patched curve25519-dalek) through relative
paths, so keep this layout:

```text
<workspace>/
  embermesh/        this repository
  ember-meshcore/   the library repository (embermesh depends on ../../ember-meshcore/meshcore)
```

MeshCore's `uf2conv.py` is vendored in `vendor/meshcore/` (see its `UPSTREAM` file), so no
upstream checkout is needed. To use another copy set `UF2CONV=/path/to/uf2conv.py`.

## Two toolchains

| Where you run `cargo` | Toolchain | Why |
|---|---|---|
| `embermesh/` (the workspace: `embermesh`, `em-radio`, `em-app`, `em-host`) | stable | Host code, simulator and tests need no nightly features. |
| `embermesh/fw-nrf/` | pinned nightly | Size flags that only nightly has. |

rustup chooses the toolchain from the directory you are in, so run firmware commands from `fw-nrf/`
and host commands from the repo root. `fw-nrf` is its own workspace and is excluded from the root
one, and `fw-nrf/.cargo/config.toml` sets the thumb target, so a host `cargo test` run from
`fw-nrf/` does not work. Run host tests from the root (see [Host tests](#host-tests)).

Release firmware builds use these nightly-only options (debug builds do not):

- `-Zlocation-detail=none` and `-Zfmt-debug=none`: no panic locations, and `{:?}` prints nothing.
- `panic = "immediate-abort"`: a panic stops at once, with no message.
- `build-std` (`core`, `alloc`, with `optimize_for_size`): the standard library is rebuilt for size.

The result is 16 to 19% smaller images. The cost: a release panic prints nothing. It traps, the
HardFault handler records it as `fault`, and `get pwrmgt.bootreason` shows `panic: fault` on the
next boot. The MPSL assert, the SoftDevice Controller fault, a failed bond erase and a failed
entropy source record their own label first (`mpsl assert`, `sdc fault`, `bond erase`,
`rng fault`). Debug builds keep the panic message.

## Build the images

```sh
cargo xtask build all
```

`cargo xtask` is a host (stable) program in `xtask/`; run it from anywhere in the repo root workspace.
It starts cargo inside `fw-nrf`, where the pinned nightly applies. Its table (`xtask/src/table.rs`,
shown by `cargo xtask list`) is the only list of boards, roles, binaries, features, flash bases and
size targets.

This builds every shipped image, one `cargo build --release` per image, and writes to
`fw-nrf/out/`:

| Chip | Files per image | Flash with |
|---|---|---|
| nRF52840 | `<name>.elf`, `<name>.bin`, `<name>.uf2` | Copy the `.uf2` to the bootloader drive |
| nRF54L15 | `<name>.elf`, `<name>.hex` (no UF2) | `cargo xtask flash` (or `tools/nrf54-flash.sh`) over SWD |

nRF52840 images (17):

| Board | Images | App base |
|---|---|---|
| Seeed XIAO nRF52840 | `xiao_nrf52840_{repeater,companion,room_server,sensor,kiss}` | `0x27000` |
| Heltec Mesh Node T1 | `heltec_t1_{repeater,companion,room_server,sensor,kiss}` | `0x26000` |
| LilyGo T-Echo | `lilygo_techo_{repeater,companion,room_server,sensor,kiss}` | `0x26000` |
| RAK3401 + RAK13302 1 W | `rak3401_1w_{repeater,companion}` | `0x26000` |

nRF54L15 images (5, plus a `-dev` copy of each): `xiao_nrf54l15_{repeater,companion,room_server,sensor,kiss}`.
The app starts at address 0. Do not flash the `-dev` copies on a node you use: they turn on
`uart-companion`, `debug-awake`, `rtt` and `hang-test` (the `hang` and `panic` console commands), and the
companion keeps its log records at the DEBUG level, for hardware testing (log over RTT: [`rtt.md`](rtt.md)).

The app base is the first address the bootloader hands to the app. It depends on the board's
SoftDevice layout (S140 v7 on the XIAO, v6.1.1 on the others), so an image only fits the boards of
its own row. `cargo xtask` checks every image: it must start at its base and end below `0xD0000` on
nRF52840 (below `0x14A000` on nRF54L15).

### Commands

| Command | Effect |
|---|---|
| `cargo xtask build all [options]` | Every shipped image, as above. |
| `cargo xtask build <board> <role> [--dev]` | One image. `--dev` is the nRF54L15 `-dev` variant. |
| `cargo xtask list` | The table: board, role, binary, chip, base, size target, shipped or debug-only, features. |
| `cargo xtask flash <board> <role> [--dev] [--serial <SERIAL>]` | Flash one built image (see below). |

Boards: `xiao-nrf52840` (`xiao`), `heltec-t1` (`t1`), `rak3401-1w` (`rak`), `lilygo-techo` (`techo`),
`xiao-nrf54l15` (`xiao54`). Roles: `companion`, `repeater`, `room-server`, `sensor`, `kiss`, and the
debug-only `bringup` and `p256-selftest`.

`flash` on an nRF52840 board finds the board by its USB serial (under `/dev/serial/by-id`), does the
1200-baud touch, waits for its UF2 drive (`/dev/disk/by-id/usb-Adafruit_nRF_UF2_<SERIAL>-0:0`), checks
the drive reports the same serial, mounts it with `udisksctl` if needed and copies the UF2. It writes
nothing else. `--serial` is required (without it the command lists the attached serials and ports and stops), because the board type cannot be read from USB and several boards share one flash base. A port that does not reappear after the flash is only a warning. On the nRF54L15
it runs `elf-guard.py` on a private copy of the ELF and flashes that copy over SWD with `probe-rs` (`--serial` is then the probe, `VID:PID:SERIAL`); `cargo xtask flash xiao54 --image <elf>` does the same for any ELF.

### Options

Set these as environment variables or arguments:

| Option | Effect |
|---|---|
| `ONLY="name1 name2" cargo xtask build all` | Build only the named images. Names are the bin names above, without `-dev`; an nRF54 name builds its release and `-dev` images. |
| `VERBOSE=1 cargo xtask build all` | Release images with every log record compiled in and the DEBUG level at run time (feature `verbose-logs`). For a companion with full logs. |
| `UF2CONV=/path/to/uf2conv.py` | Where `uf2conv.py` is. Default: `vendor/meshcore/uf2conv.py`. |
| `SOURCE_DATE_EPOCH=<unix seconds>` | Fix the build date, for a reproducible build. |
| `--bringup` | With `build all`, also build the dev-only `bringup` image (XIAO layout). Never shipped. |
| `--p256-selftest` | Also build `p256_selftest`, which runs the P-256 known-answer test on a Heltec T1. Never shipped. |
| `--bringup-nrf54`, `--p256-selftest-nrf54` | The same two dev images for the nRF54L15 (`bringup_nrf54-dev`, `p256_selftest-dev`). |
| `--target-kib N`, `--fail-kib N` | Replace the warn target and the fail gate of every image built (to test the gates). |

Any other argument stops the command with `unknown option`.

Example: build only the XIAO repeater, with an explicit `uf2conv.py`:

```sh
UF2CONV=$HOME/src/uf2conv/uf2conv.py \
ONLY="xiao_nrf52840_repeater" cargo xtask build all
```

`build all` always builds the nRF54L15 images after the nRF52840 ones. `ONLY` filters both, so a name
from one chip builds nothing for the other.

### Size gates

`cargo xtask build` prints each image's flash use and the RAM left between the statics and the 24 KB stack.
It warns when an image goes over its target, and CI fails on any `WARN` line.

| Role | Flash target | Free RAM before the stack |
|---|---|---|
| companion | 560 KiB (600 KiB for `heltec_t1_companion` and `lilygo_techo_companion`) | at least 16 KiB |
| repeater | 450 KiB | at least 64 KiB |
| room server, sensor | 360 KiB | at least 64 KiB |
| KISS | 240 KiB | at least 64 KiB |

An image over 640 KiB (nRF52840) or over the 1320 KiB app region (nRF54L15) fails the build. A
RAM shortfall only warns.

For nRF54L15 it also runs `tools/elf-guard.py` on every ELF and every hex. The guard
refuses an image that has anything outside the app window or anything in UICR. If it refuses, the
build fails and the files stay in `out/` for inspection. Do not flash them.

## Features

Everything below is a feature of the `fw-nrf` crate. `cargo xtask` picks the right set per image,
so you rarely set these by hand. Exactly one chip feature must be on.

The hardware features (`qspi`, `display`, `epd`, `gps`) are chosen per board and role in one place,
the `features` column of the table in `xtask/src/table.rs`. `cargo xtask build` passes the chip, that
row, and a log feature set by the role (`quiet-logs` for companions, `stack-logs,info-logs` for the
other shipped roles); nothing else adds features. To change what an image carries, edit its row.

| Feature | What it does | In shipped images |
|---|---|---|
| `nrf52840` | Chip: nRF52840 (UF2 bootloader, USB CDC link, RTC1 time driver). Default. | all nRF52840 images |
| `nrf54l15` | Chip: nRF54L15 (no bootloader, SWD only, UARTE20 link, GRTC time driver). Build with `--no-default-features --target thumbv8m.main-none-eabihf`. | all nRF54L15 images |
| `qspi` | Driver for the external QSPI flash (`/ext`). The build refuses a board that has the flash but not this feature. | XIAO and T-Echo only |
| `stack-logs` | Log records from the BLE stack crates. | repeater, room server, sensor, KISS |
| `quiet-logs` | Compile out every log record in release builds. | companions |
| `info-logs` | Compile out DEBUG and TRACE records in release builds. | repeater, room server, sensor, KISS |
| `verbose-logs` | Keep all records and the DEBUG level. Do not combine with `quiet-logs`. | only with `VERBOSE=1` |
| `display` | Display driver and UI (Heltec T1 TFT). | `heltec_t1_companion`, `lilygo_techo_*` (repeater, companion) |
| `epd` | The T-Echo's e-paper in place of the TFT. Implies `display`. | `lilygo_techo_repeater`, `lilygo_techo_companion` |
| `gps` | GPS receiver driver and duty cycle. | T1 and T-Echo images except KISS |
| `uart-companion` | nRF54L15 only: the companion also answers on the UART. | `-dev` images only |
| `debug-awake` | A power-off ends in an awake loop so a probe can attach. | `-dev` images only |
| `rtt` | nRF54L15 only: mirrors the log and the panic cause to RTT. | `-dev` images only |
| `p256-selftest` | On-target P-256 known-answer test image. | never |
| `dev-stats` | Log stack high-water and free RAM periodically. | never |
| `hfxo-always-held` | Hold the high-frequency crystal for the whole run (fallback). | never |
| `button-debug` | T1 button trace on a second USB serial port. Implies `display`. | never |
| `hang-test` | Adds console commands `hang` and `panic` to test boot-loop detection. | nRF54L15 `-dev` images only |
| `off-after-unplug` | Bench use: power-off waits for the USB cable to be pulled. | never |

The nRF52-only features (`display`, `epd`, `gps`, `button-debug`, `off-after-unplug`, `qspi`,
`dev-stats`) are compile errors with `nrf54l15`.

### Building one image by hand

`cargo xtask build` runs this for each image. For the XIAO repeater:

```sh
cd fw-nrf
cargo build --release --bin xiao_nrf52840_repeater \
  --no-default-features --features nrf52840,qspi,stack-logs,info-logs
```

That gives an ELF in `target/thumbv7em-none-eabihf/release/`. Turning it into a UF2 needs
`llvm-objcopy` and `uf2conv.py` (family `0xADA52840`, the app base from the table above), which is
what `cargo xtask` does. Use it unless you are changing the build.

## Host tests

Run from the repo root, on stable:

```sh
cargo test --locked --workspace
cargo test --locked --manifest-path fw-nrf/host-tests/Cargo.toml --target x86_64-unknown-linux-gnu
```

The first covers the CLI, roles and storage logic, with the host simulator (`em-host`) and
`em-conformance`, which replays the golden vectors of `ember-meshcore` into the roles (it reads
`../ember-meshcore/vectors`). The second
covers the hardware-free logic in `fw-nrf/src/pure` (panic marker, reset text, battery maths, flash
windows). CI also runs `cargo fmt --all --check` and
`cargo clippy --locked --workspace --all-targets --all-features -- -D warnings` on the workspace,
and, in `fw-nrf`, `cargo clippy --locked --lib --bins -- -D warnings` once per chip. `fw-nrf` has no
`--all-targets` or `--all-features` run: its lib and bins have no test targets (they only build for
the chip), and the chip features `nrf52840` and `nrf54l15` cannot be on together. The nRF54L15 run
is `cargo clippy --locked --lib --bins --target thumbv8m.main-none-eabihf --no-default-features
--features nrf54l15,uart-companion,debug-awake -- -D warnings` (and once more with `,rtt` added; more feature sets:
[`fw-nrf/README.md`](../fw-nrf/README.md)).

## Patched crates

Several dependencies are vendored with small patches (littlefs2, embassy-nrf, nrf-mpsl, nrf-sdc,
trouble-host, p256-cortex-m4, curve25519-dalek). See [`vendor/VENDOR.md`](../vendor/VENDOR.md) and
the `PATCHES.md` in each directory.
