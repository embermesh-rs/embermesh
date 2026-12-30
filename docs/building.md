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
| `espup` and its Espressif Rust toolchain (Rust 1.97) | ESP32-S3 images | See [ESP32-S3 toolchain](#esp32-s3-toolchain). Skip it with `--no-esp`. |
| `espflash` 4 or newer | ESP32-S3 images, flash, backup, restore, recover | `cargo install espflash --locked` |
| `esptool` 5 or newer | ESP32-S3 flash, backup, restore, recover | `pipx install esptool`. Not needed to build. |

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

### Windows

`cargo xtask` also runs on 64-bit Windows (`x86_64-pc-windows-msvc`). CI builds and tests xtask and
builds one nRF52840 image there. **With a board, only a Heltec T1 has been
tested from Windows so far.** The other boards, `restore`, `recover` and the ESP32-S3 builds have not.

Install these first:

| Need | How | For |
|---|---|---|
| MSVC build tools | "Desktop development with C++" in the Visual Studio Build Tools | everything (Rust's linker) |
| `rustup` | [rustup.rs](https://rustup.rs) | everything |
| LLVM (`clang`) | `winget install LLVM.LLVM` | nRF images. xtask also finds it in `C:\Program Files\LLVM` when it is not on `PATH` |
| Python 3 | `winget install Python.Python.3.13` | `cargo xtask` (it tries `py -3`, `python` and `python3`). The Microsoft Store stand-in is not enough |
| Git | `winget install Git.Git` | the checkout, and `backup` |
| `espup`, `espflash`, `esptool` | as in [ESP32-S3 toolchain](#esp32-s3-toolchain) | ESP32-S3 images and boards. Skip the images with `--no-esp` |
| `probe-rs` | [probe.rs](https://probe.rs) | nRF54L15 boards |

- Clone `ember-meshcore` without line-end conversion:
  `git clone -c core.autocrlf=false <url>`. This repository sets that itself (`.gitattributes`). If you
  cloned it before it had that file, clone it again.
- A short path such as `C:\src\embermesh` avoids the path length limit of some tools.
- Build with `cargo xtask build`. It selects `clang`, the shim headers and `llvm-ar` itself. A plain
  `cargo build` in `fw-nrf/` does not work on Windows, because `fw-nrf/.cargo/config.toml` names a shell
  script as the C compiler.
- `espup` writes `export-esp.ps1` in your user directory. xtask reads it (it does not run it) if only
  you, the system and administrators can change it.

These work on Linux only: `cargo xtask sign --key-file`, `sign-manifest --key-file` and `ota-keygen`
(xtask checks the owner and mode of a key file, and has no such check on Windows; use `--key-stdin`
to sign), and the `tools/*.sh` scripts. CI runs the host tests of the other crates on Linux only.

## Three toolchains

| Where you run `cargo` | Toolchain | Why |
|---|---|---|
| `embermesh/` (the workspace: `embermesh`, `em-radio`, `em-app`, `em-host`) | stable | Host code, simulator and tests need no nightly features. |
| `embermesh/fw-nrf/` | pinned nightly | Size flags that only nightly has. |
| `embermesh/fw-esp/` | `esp` (Espressif Rust 1.97, from `espup`) | The Xtensa target of the ESP32-S3 exists only there. |

rustup chooses the toolchain from the directory you are in, so run firmware commands from `fw-nrf/`
or `fw-esp/` and host commands from the repo root. `fw-nrf` and `fw-esp` are their own workspaces and
are excluded from the root one. Their `.cargo/config.toml` files set the firmware target, so a host
`cargo test` run from either directory does not work. Run host tests from the root (see
[Host tests](#host-tests)).

### ESP32-S3 toolchain

Install once:

```sh
cargo install espup --locked
espup install --targets esp32s3 --toolchain-version 1.97.0.0
cargo install espflash --locked
pipx install esptool
```

The uplink and observer images (feature `wifi`) build a minimal MbedTLS profile from C (TLS 1.2
client, four ECDHE-ECDSA/RSA AES-GCM suites; see `tls-min` in `fw-esp/Cargo.toml`) with the Xtensa GCC, which
needs `cmake` and `make` on the host as well (for example `sudo apt install cmake build-essential`).
The `libclang` that bindgen uses comes from `espup` (`LIBCLANG_PATH`, below).

`espup` writes `~/export-esp.sh`, which sets `LIBCLANG_PATH` and puts the Xtensa compiler on
`PATH`. You do not have to `source` it for `cargo xtask`: xtask reads the file itself (it does not
run it). It reads the file only if it is a regular file that you own and that group and others
cannot write. `espup` may create it group-writable, so run:

```sh
chmod go-w ~/export-esp.sh
```

If you already sourced it, xtask uses your environment. Sourcing it is harmless for the nRF
builds too: xtask removes `LIBCLANG_PATH` and the Espressif directories from `PATH` before it runs
cargo in `fw-nrf`, because that `libclang` breaks the nRF radio crates. Your own commands, such as
a plain `cargo build` in `fw-nrf`, do not get this clean-up.

`cargo xtask` stops with a message if the `esp` toolchain is missing or is not Rust 1.97, or if
`espflash` is missing. `cargo xtask build all --no-esp` leaves the ESP32-S3 images out and does not
look for these tools.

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
| nRF52840 | `<name>.elf`, `<name>.bin`, `<name>.uf2`, `<name>-ota.zip` | Copy the `.uf2` to the bootloader drive. The `-ota.zip` is for BLE DFU ([ota.md](ota.md#nrf52840-boards-ble-dfu)) |
| nRF54L15 | `<name>.elf`, `<name>.hex` (no UF2) | `cargo xtask flash` (or `tools/nrf54-flash.sh`) over SWD |
| ESP32-S3 | `<name>.elf`, `<name>.bin`, `<name>-merged.bin`, in `fw-esp/out/`; also `<name>.ota` for the companion, repeater, room server, their `_uplink` images, the bridge repeaters and the observer | `cargo xtask flash` over USB. The `.ota` is for [OTA updates](ota.md#esp32-s3-boards-wifi-hotspot) |

nRF52840 images (43):

| Board | Images | App base |
|---|---|---|
| Seeed XIAO nRF52840 | `xiao_nrf52840_{repeater,companion,room_server,sensor,kiss}`, `xiao_nrf52840_repeater_bridge_rs232` | `0x27000` |
| Heltec Mesh Node T1 | `heltec_t1_{repeater,companion,room_server,sensor,kiss}` | `0x26000` |
| LilyGo T-Echo | `lilygo_techo_{repeater,companion,room_server,sensor,kiss}` | `0x26000` |
| RAK3401 + RAK13302 1 W | `rak3401_1w_{repeater,companion}`, `rak3401_1w_repeater_bridge_rs232` | `0x26000` |
| RAK4631 WisBlock core | `rak4631_{repeater,companion,room_server,sensor,kiss}` | `0x26000` |
| Heltec Mesh Node T096 | `heltec_t096_{repeater,companion,room_server,sensor,kiss}` | `0x26000` |
| Seeed T1000-E | `seeed_t1000e_{repeater,companion,maint,wipe}`, and the dev-only `bringup_t1000e` | `0x27000` |
| Seeed SenseCAP Solar Node P1 (untested) | `seeed_sensecap_solar_{repeater,companion,room_server,sensor,kiss}` | `0x27000` |
| Heltec Mesh Node T114 (untested) | `heltec_t114_{repeater,companion,room_server,sensor,kiss}` | `0x26000` |
| Seeed Wio Tracker L1 (untested) | `seeed_wio_tracker_l1_{repeater,companion,room_server,sensor,kiss}` | `0x27000` |
| RAK WisMesh Tag (untested) | `rak_wismesh_tag_{repeater,companion,room_server,sensor,kiss}` | `0x26000` |
| Elecrow ThinkNode M3 (untested) | `elecrow_thinknode_m3_{repeater,companion,room_server,sensor,kiss}` | `0x26000` |
| Elecrow ThinkNode M1 (untested) | `elecrow_thinknode_m1_{repeater,companion,room_server,sensor,kiss}` | `0x26000` |
| LilyGo T-Echo Lite (untested) | `lilygo_techo_lite_{repeater,companion,room_server,sensor,kiss}` | `0x26000` |

The RAK4631 images are built (also by `build all`) and released. They carry the
`env-sensors` feature. The T1000-E's companion and repeater are built the same way and released.
They carry the `lr1110` and `gps` features. Its `maint` and `wipe` carry neither
and go into the tools bundle, as the other nRF52840 boards' tools. The T1000-E has no screen, so
its companion is the display-less one. `bringup_t1000e` is the first image to flash on new
hardware: it checks the radio, GPS and battery and never transmits; it is dev only and never
shipped. The Heltec T096 images have the T1's features (`display` on the companion,
`gps` on every role but KISS) and size targets.

The SenseCAP Solar Node P1 and Heltec T114 images are released, marked Untested, with the RAK4631's
role set (their `maint` and `wipe` go into the tools bundle). The Solar Node's carry `qspi` (the
XIAO's 2 MB flash holds `/ext`, as in ZephCore) and, but for KISS, `gps`; it uses the XIAO's
bootloader layout. The T114's carry `gps` but for KISS and never `display`: the T114 is headless
and its TFT stays off.

The Wio Tracker L1 and WisMesh Tag images are released, marked Untested, with the same role set and
size targets. The L1's carry `qspi` (its 2 MB flash holds `/ext`, as in ZephCore), `env-sensors`
(the Grove port) and, but for KISS, `gps`; its OLED is not driven. The Tag's carry `gps` but for
KISS. The L1 images are not for the Wio Tracker L1 1W.

The ThinkNode M3 images are released, marked Untested, with the same role set and size targets (its
`maint` and `wipe` go into the tools bundle). They carry `lr1110` and, but for KISS, `gps`. It has
no screen, so its companion is the display-less one.

The ThinkNode M1 and T-Echo Lite images are released, marked Untested, with the T-Echo's role set and
size targets. The M1's have the T-Echo's features. The T-Echo Lite's add `epd-192x176`, its screen
size, and have no `qspi`: its flash is not used, so contacts and channels are in the chip's own flash.

The `repeater_bridge_rs232` images are the repeater with an RS232 bridge: see
[bridges.md](bridges.md). They are enabled in the image table (`BRIDGE_RELEASED`) but not yet collected into releases: build them yourself.

nRF54L15 images (7, plus a `-dev` copy of each): `xiao_nrf54l15_{repeater,companion,room_server,sensor,kiss}` and, for the
AB Labs XIAO LR2021 carrier (`xiao54lr`, feature `lr2021`), `ablabs_xiao_nrf54l15_lr2021_{companion,repeater}`. The carrier's
images are built but not released. The dev-only `bringup_nrf54_lr2021` checks the radio and never transmits.
The app starts at address 0. Do not flash the `-dev` copies on a node you use: they turn on
`uart-companion`, `debug-awake`, `rtt` and `hang-test` (the `hang` and `panic` console commands), and the
companion keeps its log records at the DEBUG level, for hardware testing (log over RTT: [`rtt.md`](rtt.md)).

ESP32-S3 images (built last; `cargo xtask list` shows them all):

| Board | Images | Status |
|---|---|---|
| Seeed XIAO ESP32-S3 + Wio-SX1262 (8 MB) | `xiao_esp32s3_{companion,repeater,room_server,sensor,kiss}`, `xiao_esp32s3_{repeater,room_server}_uplink`, `xiao_esp32s3_observer`, `xiao_esp32s3_repeater_bridge_{rs232,espnow}` | The release board. The observer and the `_uplink` images are released; the bridge images are not yet collected into releases. |
| RAK3112 (the ESP32-S3 module on the RAK3312 core, 16 MB) | `rak3112_{companion,repeater,room_server,sensor,kiss}`, `rak3112_{repeater,room_server}_uplink`, `rak3112_observer`, `rak3112_repeater_bridge_{rs232,espnow}` | Released, marked Untested (not soaked yet; expect bugs; its bridge images are not yet collected into releases). The companion (BLE, the companion's WiFi and the OTA hotspot, as the XIAO's) is untested on hardware. |
| B&Q Station G2 (16 MB) | `station_g2_{companion,repeater,room_server,sensor,kiss}`, `station_g2_{repeater,room_server}_uplink`, `station_g2_observer`, `station_g2_repeater_bridge_espnow` | Released, marked Untested (not tested on hardware). Its bridge image is not yet collected into releases. |
| LilyGo T-Beam Supreme, SX1262 (8 MB) | `lilygo_tbeam_supreme_{companion,repeater,room_server,sensor,kiss,observer}` | Released, marked Untested (not tested on hardware). |
| LilyGo T-Deck (16 MB, 8 MB PSRAM) | `lilygo_tdeck_companion` | Released. The companion with the on-device UI on the display, keyboard and trackball (feature `tdeck-ui`), and a WiFi station started on demand next to BLE with the on-device update controller (feature `handheld-hotspot`): a web upload page, a self-update from a URL, a Bluetooth upload and a live WPA2 hotspot for the upload page, opened on the device or by a local `start ota`. An update installs only by a decision on the device; see [ota.md](ota.md#lilygo-t-deck). Its size limit is its own smaller OTA slot (7920 KiB), not the XIAO's. |

The T-Deck's display shares the SPI bus with the radio; the radio has priority. Its companion
image runs the role on the PSRAM.

The T-Deck's Apps tile lists the apps the node offers; the first is System info: the firmware
version and build, the running slot with the image size against the slot size, the static RAM (`.data` and `.bss` without the heap array that lies in `.bss`, which the heap rows count; the label says "Static, no heap"),
the internal and PSRAM heaps (used of size, with a bar), the least free space the main stack has
had since boot, the last reset reason, the uptime and the card. The page is not live: it reads
the node when it opens and about every 5 s while it is open. The stack figure covers the main
stack, which the main executor's tasks share; the BLE controller's threads and the radio's
interrupt executor are not measured.

A GPS module fitted to the T-Deck (an NMEA module on UART1: GPIO43 to the module's RX, GPIO44
from its TX, as upstream MeshCore wires it) works like the GPS of the T1 and the T-Echo: the same
`gps` commands, prefs and duty cycle, the GPS clock, the position in telemetry for a requester
with the location permission, and in adverts only as `gps advert` (`advert.loc`) allows (`none`
by default). The receiver is off until `gps on` (or the app's GPS switch). At every start, also
with the GPS off, the firmware listens at 38400, 115200 and 9600 baud in turn and keeps the first
speed that brings NMEA until the next restart; if none does, it tries once more, and again when the
GPS is switched on. If nothing is heard then either, the GPS counts as not found until a restart.
The start takes about 4 s with a module and 9 s without; a `gps on` in that time applies when it is
done. It asks the module for
its version once (MediaTek, CASIC, Quectel and u-blox queries, none of which changes a setting)
and logs the identification replies (`TXT` sentences and the version replies); of any other
proprietary sentence it logs only the name, never the fields, which can hold a position. The T-Deck has no GPS supply switch. With `gps off`, and between
the fixes of the duty cycle, a u-blox module is put into its software standby and checked to have
gone silent; any other module keeps running and is only no longer read. Settings, Device shows the
GPS state and the last position. `VERBOSE=1 cargo xtask build lilygo-tdeck companion` builds it
with every log record and its USB as a console (BLE only for the app); it also shows a test
picture at boot and logs the display's redraw timings. `cargo xtask build lilygo-tdeck bringup`
builds the bench-only `lilygo_tdeck_ui_stress` image (feature `ui-stress`: full-screen redraws
without pause, for the bus contention test; built with the environment variable
`EM_UI_STRESS_SETTINGS` set, it first walks once through the settings editors and changes the
node's name and back, its radio preset to "USA" and its TX power by +1 dB, saved for the next boot:
set the radio and the power back over the console before it restarts; with `sd-bench` it logs every backup passphrase and
takes `sd dump <n>` and `sd rm <n>` on its console); it is never in `build all`, a release or a
signed image, and never goes on a node in use; `sd-bench` cannot be built without `ui-stress`
(a `compile_error!`), and the image warns at boot that it logs passphrases. The verbose and
bench builds also take `sd status`, `sd use`, `sd accept`, `sd backup`, `sd backup id`,
`sd delete-backup` and `sd delete-old` on the USB console, the Storage screen's actions. **These
console commands are for development only:** they act at once, without the confirmations the
Storage screen asks for, and anyone with the USB cable can use them: `sd backup id` writes a
backup that holds the node's private key (its passphrase shows on the screen) and `sd delete-old`
deletes the card folders of other identities. Never leave a verbose image on a node in use. The
microSD card is described in [flashing.md](flashing.md#the-t-decks-microsd-card). Flash it with `cargo xtask flash lilygo-tdeck --image fw-esp/out/lilygo_tdeck_ui_stress.elf
--serial <MAC>`.

The `repeater_bridge_rs232` and `repeater_bridge_espnow` images are the repeater with a bridge to a
second repeater: see [bridges.md](bridges.md). They are the node role `repeater`, so an OTA moves a
node between them and the plain repeater. Their warn targets are 858 KiB (RS232) and 863 KiB
(ESP-NOW). They keep the OTA hotspot of the plain repeater, and log at WARN like it. The bridge images are enabled in the image table (`BRIDGE_RELEASED` in `xtask/src/table.rs`) but not yet collected into releases; build them yourself.

The `repeater` and `room_server` images carry WiFi OTA only (about 835 KiB, warn target 838 KiB). The
`repeater_uplink` and `room_server_uplink` images are the same roles with the MQTT broker uplink
(feature `wifi`: TLS, the WebSocket client, the PSRAM heap and a network thread), about 1.06 MiB,
warn target 1105 KiB; the uplink stays off until `uplink.enable on`. They have no OTA hotspot:
they take updates over the uplink's WiFi station ([ota.md](ota.md#uplink-images)), so OTA needs the
uplink on. They are built and signed like the plain images, and the XIAO ESP32-S3 ones are released (`UPLINK_RELEASED` in
`xtask/src/table.rs`; the RAK3112 ones too, marked Untested). A node can
move between the two over the air: the `.ota`
package of an `_uplink` image names the plain role (`repeater`, `room-server`), so the node accepts
it ([ota.md](ota.md#switching-between-feature-sets)).

Feature sets are rows of the image table (`xtask/src/table.rs`): one row per image with its board,
role, `fw-esp` binary, Cargo features and size target. `cargo xtask list` prints it. A further optional
feature set is a further row (and a `[[bin]]` in `fw-esp/Cargo.toml`), not a new build mode.

The observer images (see [observer.md](observer.md)) are about 1.0 MB: the WiFi driver, the TCP/IP
stack and the TLS library dominate them (they have no OTA hotspot: `start ota` opens the upload
page on the station). Their warn target is 997 KiB, and they need 64 KiB of free
RAM.

`xtask` flashes the `.elf` (see [flashing.md](flashing.md#esp32-s3-xiao-esp32-s3-and-rak3112)).
`<name>.bin` is the app image that the size gate measures. `<name>-merged.bin` is the bootloader,
partition table and app in one file for a blank chip at address 0. Its use by hand is not covered
here.

The ESP32-S3 images warn above their size targets in `xtask/src/table.rs` and fail above 1776 KiB.
That limit is the smaller of the two OTA app slots (`ota_1` on the XIAO), so every image fits
either slot. It is measured on the `.bin`. The targets:

| Images | Warn target |
|---|---|
| companion | 1236 KiB (with the companion WiFi) |
| repeater, room server | 843 KiB |
| RS232 bridge repeater | 863 KiB |
| ESP-NOW bridge repeater | 868 KiB |
| sensor, KISS | 430 KiB |
| observer | 997 KiB |
| repeater and room server uplink | 1108 KiB |

A build with an OTA public key (`EM_OTA_PUBKEY`, what the release ships) is 0.05 to 0.75 KiB larger (the uplink and observer images most)
than a keyless dev build, so a keyless build can pass a target the release build misses. CI
therefore builds the ESP32-S3 images with a fixed stand-in public key, so its size gates measure
the release sizes. The key is CI-only: nobody holds its private half, so those images accept no
update from anyone, and they must never be published or flashed to a node in use. Plain
`cargo xtask build all` stays keyless. To see the sizes CI sees:

```sh
EM_OTA_PUBKEY=c48354bcc834b69c9ed0748cadb776d869687660b9cd0950dd0924c19e9610e0 cargo xtask build all
```

The build also fails if an ELF contains the text `fault test`, which marks the bench-only
`fault-test` feature, and writes no files for it.

The app base is the first address the bootloader hands to the app. It depends on the board's
SoftDevice layout (S140 v7 on the XIAO, v6.1.1 on the others), so an image only fits the boards of
its own row. `cargo xtask` checks every image: it must start at its base and end below `0xD0000` on
nRF52840 (below `0x14A000` on nRF54L15).

### Commands

| Command | Effect |
|---|---|
| `cargo xtask build all [options]` | Every shipped image, as above. |
| `cargo xtask build <board> <role> [--dev]` | One image. `--dev` is the nRF54L15 `-dev` variant. |
| `cargo xtask build <board> companion --dmg-test` | Bench only: an nRF52840 companion with the radio's `dmg-test` feature, written as `<image>-dmg-test.uf2` (and `.elf`, `-ota.zip`). Copy the UF2 to the board's bootloader drive by hand; `flash` does not pick it up. Never for a node in use. |
| `cargo xtask build <board> companion --crypto-v2` | Experimental: an nRF52840 companion with the `crypto-v2` feature (FluxCore-compatible v2 crypto and the `get/set crypto*` commands, see [differences.md](differences.md#experimental-crypto-v2-bench-image-only)), written as `<image>-cryptov2.uf2` (and `.elf`, `-ota.zip`); with `--dmg-test` too, `<image>-dmg-test-cryptov2`. `cargo xtask flash <board> companion --crypto-v2 --serial <SERIAL>` flashes it. Never in `build all` or a release. Never for a node in use. |
| `cargo xtask build <board> repeater --ext-probe` | Bench only: a repeater with a test extension that crashes the node on command (`xiao-nrf52840`, `xiao-nrf54l15`, `xiao-esp32s3`), written as `<image>-ext-probe`. `cargo xtask flash <board> repeater --ext-probe` flashes it. See [extensions.md](extensions.md#the-test-extension). Never in `build all` or a release. Never for a node in use. |
| `cargo xtask` or `cargo xtask menu` | In a terminal: choose a board, role and build, then build and flash it (see [flashing.md](flashing.md#build-and-flash-from-a-menu)). Without a terminal, `cargo xtask` prints the usage. |
| `cargo xtask list [--json]` | The table: board, role, binary, chip, base, size target, shipped or debug-only, features. `--json` prints the boards (with their release status: `released`, `untested` or `unreleased`) and the images as one JSON document, for the release scripts. |
| `cargo xtask flash <board> <role> [--build] [--dev] [--serial <SERIAL>] [--backup <dir>] [--erase-data]` | Flash one image (see below). An image that is missing or reports another version is built first (ESP32-S3: only with `EM_OTA_PUBKEY` set); `--build` always builds it. `--backup` and `--erase-data` are for the ESP32-S3 boards. In a terminal, without `--serial` it lists the connected boards and asks which ([board picker](flashing.md#the-board-picker)). |
| `cargo xtask sign <file.ota>... [--key-file <path> \| --key-stdin]` | Sign ESP32-S3 OTA packages in place. See [OTA packages](#ota-packages). |
| `cargo xtask ota-keygen <dir>` | Make an OTA signing key in `<dir>` and print its public key. |

Boards: `xiao-nrf52840` (`xiao`), `heltec-t1` (`t1`), `heltec-t096` (`t096`), `rak3401-1w` (`rak`), `rak4631` (no alias: `rak` is the RAK3401), `seeed-t1000e` (`t1000e`), `seeed-sensecap-solar` (`solar-p1`), `heltec-t114` (`t114`), `seeed-wio-tracker-l1` (`wio-l1`), `rak-wismesh-tag` (`wismesh-tag`), `elecrow-thinknode-m3` (`m3`), `elecrow-thinknode-m1` (`m1`), `lilygo-techo-lite` (`techo-lite`), `lilygo-techo` (`techo`),
`xiao-nrf54l15` (`xiao54`), `ablabs-xiao-nrf54l15-lr2021` (`xiao54lr`), `xiao-esp32s3` (`xiaos3`), `rak3112`, `lilygo-tdeck` (`tdeck`), `lilygo-tbeam-1w` (`tbeam1w`), `station-g2` (`g2`), `lilygo-tbeam-supreme` (`tbeams3`). Roles: `companion`, `repeater`, `room-server`, `sensor`, `kiss`, `observer` and the uplink images `repeater-uplink` and `room-server-uplink` (short name `room-uplink`) (ESP32-S3 boards only), the bridge repeaters
`repeater-bridge-rs232` (XIAO nRF52840, RAK3401, both ESP32-S3 boards) and `repeater-bridge-espnow`
(ESP32-S3 boards only), and the debug-only `bringup` and `p256-selftest`.

The RAK3401 and the RAK4631 look the same to the stock RAK bootloader, so the board name you give
and `--serial` are the only guard between them. The Heltec T1 and T096 are told apart when the
bootloader names its board (a T1 id such as `Heltec-T1` or `mesh-node-t1` is refused for the
T096, an id with `T096` for the T1), but a bootloader that only says "Heltec" is accepted for
both, so there too the board name and `--serial` are the guard.

Two tool images exist per nRF52840 board and are never nodes: `maint` (the backup and restore
server) and `wipe`. The `wipe` image erases `/lfs` (identity and contacts), then the bond store and,
on the XIAO, the T-Echo, the ThinkNode M1, the SenseCAP Solar Node and the Wio Tracker L1, the external flash, reads every byte back, and
resets into the UF2 bootloader; it does this on every boot, so it only ever leaves a blank node. If
a board's external flash cannot be opened (it does not answer with the board's JEDEC id), the wipe
stops before the bootloader and no drive appears: it did not finish. `build <board> wipe` writes `<image>.uf2`, `-ota.zip` and
`<board>_WIPE-identity-and-contacts.uf2`. `cargo xtask flash` refuses it: the web flasher puts it on
a node after a backup. Both tool images, and the OTAFIX bootloader updaters pinned in
`.github/otafix.lock` (fetched, sha256-checked and repackaged by `.github/scripts/otafix.sh` with
`cargo xtask otafix-pack`), are published only inside `embermesh-tools-<tag>.tar.gz`. So are the
GDFU updaters pinned in `.github/gdfu.lock` (`.github/scripts/gdfu.sh` and `cargo xtask gdfu-pack`,
which also checks the radio marker of the board and band) and GDFU's licence,
`.github/gdfu-LICENSE.txt`. The other licences go in too, and are also release files of their own:
`LICENSE`, `THIRD_PARTY_NOTICES.txt` (the software of others in the images and tools) and Lua's
(`vendor/lua/LICENSE`) as `LICENSE-lua.txt`, because Lua is part of the T-Deck companion.

`flash` on an nRF52840 board finds the board by its USB serial (under `/dev/serial/by-id`), does the
1200-baud touch, waits for its UF2 drive (`/dev/disk/by-id/usb-Adafruit_nRF_UF2_<SERIAL>-0:0`), checks
the drive reports the same serial, mounts it with `udisksctl` if needed, checks the bootloader's
`INFO_UF2.TXT` as `backup` does (a Model or Board-ID of another board is refused; one the tool does
not know needs `--allow-unknown-bootloader`) and copies the UF2. It writes nothing else. `--serial` is required (without it the command lists the attached serials and ports and stops), because the board type cannot be read from USB and several boards share one flash base. A port that does not reappear after the flash is only a warning. On the nRF54L15
it runs `elf-guard.py` on a private copy of the ELF and flashes that copy over SWD with `probe-rs` (`--serial` is then the probe, `VID:PID:SERIAL`; it is required for `xiao54lr`, which has no default probe, and the xiao54 default probe is refused there; the board and probe are printed before anything is written); `cargo xtask flash xiao54 --image <elf>` does the same for any ELF. On the ESP32-S3 boards
`--serial` is the board's MAC address and is required; see
[flashing.md](flashing.md#esp32-s3-xiao-esp32-s3-and-rak3112).

### Options

Set these as environment variables or arguments:

| Option | Effect |
|---|---|
| `ONLY="name1 name2" cargo xtask build all` | Build only the named images. Names are the bin names above, without `-dev`; an nRF54 name builds its release and `-dev` images. |
| `VERBOSE=1 cargo xtask build all` | Release images with every log record compiled in and the DEBUG level at run time (feature `verbose-logs`). For a companion with full logs. |
| `UF2CONV=/path/to/uf2conv.py` | Where `uf2conv.py` is. Default: `vendor/meshcore/uf2conv.py`. |
| `EM_OTA_PUBKEY=<64 hex digits>` | The OTA public key to build into the ESP32-S3 images. Set: a release build that takes only packages signed by the matching key. Unset or empty: a dev build that accepts unsigned packages. An all-zero or invalid key stops the build. Only the ESP32-S3 build sees it. See [OTA packages](#ota-packages). |
| `EM_TDECK_CPU_MHZ=80\|160\|240` | The LilyGo T-Deck's CPU clock in MHz. Unset: 240, the chip's maximum. 160 saves power, but a full-screen redraw takes about 100 ms instead of 78 ms and the signature checks are 1.5 times slower; 80 is slower again. Any other value stops the build. Only the T-Deck image sees it. |
| `SOURCE_DATE_EPOCH=<unix seconds>` | Fix the build date, for a reproducible build. |
| `EM_RELEASE_TAG=<tag>` | The release tag the images are built for. Unset or empty: they report the plain version. See [The version](#the-version). |
| `--bringup` | With `build all`, also build the dev-only `bringup` image (XIAO layout). Never shipped. |
| `--p256-selftest` | Also build `p256_selftest`, which runs the P-256 known-answer test on a Heltec T1. Never shipped. |
| `--bringup-nrf54`, `--p256-selftest-nrf54` | The same two dev images for the nRF54L15 (`bringup_nrf54-dev`, `p256_selftest-dev`). |
| `--no-esp` | With `build all`, leave out the ESP32-S3 images. It prints how many it skipped, and needs no Espressif tools. |
| `--target-kib N`, `--fail-kib N` | Replace the warn target and the fail gate of every image built (to test the gates). |
| `EMBERMESH_ALLOW_NO_GIT=1` | For `backup`, `restore` and `recover`: accept a backup directory when `git` is not installed. `NRF54_ALLOW_NO_GIT` still works when this one is unset. |

Any other argument stops the command with `unknown option`. `--no-esp` with a single image
(`build <board> <role>`) is an error.

Example: build only the XIAO repeater, with an explicit `uf2conv.py`:

```sh
UF2CONV=$HOME/src/uf2conv/uf2conv.py \
ONLY="xiao_nrf52840_repeater" cargo xtask build all
```

`build all` always builds the nRF54L15 images after the nRF52840 ones, and the ESP32-S3 images last.
`ONLY` filters all of them, so a name from one chip builds nothing for the others.

### The version

`embermesh/src/version.rs` is the one place that defines the version, `<upstream MeshCore
version>.<EmberMesh revision>`. A normal build reports it as it is.

An image built for a pre-release also reports its number. The Release workflow gives the tag to
every build in the environment variable `EM_RELEASE_TAG`, which `version.rs` reads:

| `EM_RELEASE_TAG` | `ver` reports |
|---|---|
| unset or empty | `EmberMesh v1.19.0.1` |
| `v1.19.0.1` (a final release) | `EmberMesh v1.19.0.1` |
| `v1.19.0.1-rc.8` (a pre-release) | `EmberMesh v1.19.0.1-rc.8` |

So a node on a pre-release sees the final release as newer. The pre-releases `v1.19.0.1-rc.1` to
`rc.7` were built before this and report `1.19.0.1`.

- The build stops when the tag is not one of this version, or has more than 15 characters
  (`v1.19.0.1-rc.99`): the version field of an [OTA package](#ota-packages) would cut it. The
  Prerelease workflow does not make such a tag. Raise the EmberMesh revision instead.
- Set the variable for the whole command, `EM_RELEASE_TAG=<tag> cargo xtask build ...`: `xtask` has
  the version built in too, and stops when its own tag is another one. A changed tag builds
  everything that depends on the version again.
- Images built with a tag stay in the output folder. `cargo xtask flash` and `restore --app` read the
  version of the image they find there, and build it again when it is not the one a build would give
  it now. So a later `flash` without the variable does not put a release's number on your node.
- The Release workflow reads the version back from every image, before it signs a package and before
  it publishes, and stops if one is not the tag's. You can do the same:

  ```sh
  python3 -I .github/scripts/check-image-versions.py v1.19.0.1-rc.8 fw-nrf/out/xiao_nrf52840_companion.uf2
  ```

### OTA packages

Two kinds of update package come out of a build. How to use them is in [ota.md](ota.md).

- **nRF52840: `<name>-ota.zip`.** A BLE DFU package for the Adafruit bootloader, made for every
  shipped nRF52840 image. It holds the application at the board's app base and the SoftDevice ID
  of the board's bootloader: `0x0123` (S140 7.3.0) on the XIAO, SenseCAP Solar Node P1 and Wio Tracker L1, `0x00B6` (S140 6.1.1) on the Heltec T1,
  Heltec T096, Heltec T114, T-Echo, RAK3401, RAK4631, WisMesh Tag, ThinkNode M3, ThinkNode M1 and T-Echo Lite. The same input gives the same file.
- **ESP32-S3: `<name>.ota`.** A 160-byte header plus the app image, for the companion, repeater,
  room server and observer images. `build` writes it **unsigned**. A node built with a key refuses
  an unsigned package; sign it with `cargo xtask sign`.

The ESP32-S3 images carry the OTA public key from `EM_OTA_PUBKEY`:

```sh
cargo xtask ota-keygen ~/em-ota-test-key        # prints the public key
EM_OTA_PUBKEY=<public key> cargo xtask build xiaos3 repeater
cargo xtask sign fw-esp/out/xiao_esp32s3_repeater.ota \
  --key-file ~/em-ota-test-key/em-ota-signing-key.hex
```

Without `EM_OTA_PUBKEY` the image is a **dev build**: it takes unsigned packages from anyone who
can reach its upload page, and `sign` refuses it. Do not run a dev build on a node in the field.
`sign` also refuses a bench image (built with `fault-test`, `dev-stats`, `dmg-test` or `ext-probe`, for example) and an image built for
another key. The key file must be outside any git work tree and not readable by group or others.
Release signing runs in CI, with the key on standard input: see
[ota.md](ota.md#signing-releases).

### The ESP32-S3 app descriptor

Every ESP32-S3 image carries an ESP-IDF app descriptor (`esp_app_desc_t`) at the start of its
app image, so a flasher, `esptool image-info` and OTA tools can tell what a file or a board runs:

| Field | Value |
|-------|-------|
| `version` | The firmware version, as `ver` reports it without the `EmberMesh v`: `1.19.0.1`, or `1.19.0.1-rc.8` for a pre-release. |
| `project_name` | `embermesh-<role>`, the role as in `cargo xtask list`: `embermesh-companion`, `-repeater`, `-room-server`, `-sensor`, `-kiss`, `-observer`, `-repeater-uplink`, `-room-server-uplink`. The two bridge images are `embermesh-bridge-rs232` and `embermesh-bridge-espnow` (the field holds 31 bytes). The dev bins are `embermesh-bringup`, `-radio-test`, `-ota-test`, `-chiptest` and `-net-spike`. The LilyGo T-Deck images (`lilygo_tdeck_companion` and the bench image `lilygo_tdeck_ui_stress`) name the board instead: `embermesh-tdeck-companion`, which `cargo xtask flash` and `backup` read from a node to tell a T-Deck from a RAK3112 (they also take `lilygo-tdeck`, the name of older T-Deck images). |
| `time`, `date` | The build time and date in UTC (`HH:MM:SS`, `YYYY-MM-DD`), from `SOURCE_DATE_EPOCH` when set, so the same sources give the same image. |

```sh
esptool --chip esp32s3 image-info fw-esp/out/xiao_esp32s3_repeater.bin
# Project name: embermesh-repeater
# App version: 1.19.0.1
```

The version comes from `embermesh/src/version.rs` (see [The version](#the-version)). `cargo xtask build`
reads the descriptor back from each ESP32-S3 app image and fails when it does not carry that
version and the image's name. The descriptor is not part of the OTA package check: the package
header and the key block do not depend on it.

### Size gates

`cargo xtask build` prints each image's flash use, its main stack and the RAM left between the statics and the stack.
It warns when an image goes over its target, and CI fails on any `WARN` line.

| Role | Flash target | Free RAM before the stack |
|---|---|---|
| companion | 560 KiB (600 KiB with a screen: `heltec_t1_companion`, `heltec_t096_companion`, `lilygo_techo_companion`, `elecrow_thinknode_m1_companion`, `lilygo_techo_lite_companion`) | at least 16 KiB |
| repeater (also the RS232 bridge repeater) | 450 KiB | at least 64 KiB |
| room server, sensor | 360 KiB | at least 64 KiB |
| KISS | 240 KiB | at least 64 KiB |

An image over 640 KiB (nRF52840) or over the 1320 KiB app region (nRF54L15) fails the build. A
RAM shortfall only warns.

An image with the wrong main stack fails the build. All mesh work and the interrupts share this
stack, and a node that overruns it restarts. The sizes are in `xtask/src/table.rs`
(`Image::stack_kib`):

| Images | Main stack |
|---|---|
| nRF52840 companion | 32 KiB |
| nRF54L15 companion | 27 KiB (`-dev`: 25 KiB) |
| other nRF images | 24 KiB |
| ESP32-S3 companion | at least 40 KiB |
| other ESP32-S3 images | at least 32 KiB |

On the nRF chips `fw-nrf/memory_x.rs` reserves the stack, and the build checks that it matches the
table. On the ESP32-S3 the stack is the internal RAM that the statics and the heap leave.

For nRF54L15 it also runs `tools/elf-guard.py` on every ELF and every hex. The guard
refuses an image that has anything outside the app window or anything in UICR. If it refuses, the
build fails and the files stay in `out/` for inspection. Do not flash them.

## Features

Everything below is a feature of the `fw-nrf` crate. `cargo xtask` picks the right set per image,
so you rarely set these by hand. Exactly one chip feature must be on.

The hardware features (`qspi`, `display`, `epd`, `gps`) are chosen per board and role in one place,
the `features` column of the table in `xtask/src/table.rs`. `cargo xtask build` passes the chip, that
row, the low-battery feature of the server roles (`low-battery`, or `eco` on a board that cannot read
its battery), and a log feature set by the role (`quiet-logs` for companions, `stack-logs,info-logs` for the
other shipped roles); nothing else adds features. To change what an image carries, edit its row.

| Feature | What it does | In shipped images |
|---|---|---|
| `nrf52840` | Chip: nRF52840 (UF2 bootloader, USB CDC link, RTC1 time driver). Default. | all nRF52840 images |
| `lr2021` | Radio: the LR2021 driver in place of the SX126x one. nRF54L15 only; set by `cargo xtask` for the `xiao54lr` images. | `xiao54lr` images |
| `lr1110` | Radio: the LR1110 driver in place of the SX126x one. nRF52840 only; set by `cargo xtask` for the `seeed-t1000e` companion and repeater and the `elecrow-thinknode-m3` node roles. | `seeed_t1000e_{companion,repeater}`, `bringup_t1000e`, the five `elecrow_thinknode_m3_*` role images |
| `nrf54l15` | Chip: nRF54L15 (no bootloader, SWD only, UARTE20 link, GRTC time driver). Build with `--no-default-features --target thumbv8m.main-none-eabihf`. | all nRF54L15 images |
| `qspi` | Driver for the external QSPI flash (`/ext`). The build refuses a board that has the flash but not this feature. | XIAO, SenseCAP Solar Node P1, Wio Tracker L1, T-Echo and ThinkNode M1 only |
| `stack-logs` | Log records from the BLE stack crates. | repeater, room server, sensor, KISS |
| `quiet-logs` | Compile out every log record in release builds. | companions |
| `info-logs` | Compile out DEBUG and TRACE records in release builds. | repeater, room server, sensor, KISS |
| `verbose-logs` | Keep all records and the DEBUG level. Do not combine with `quiet-logs`. | only with `VERBOSE=1` |
| `display` | Display driver and UI (Heltec T1 and T096 TFT). | `heltec_t1_companion`, `heltec_t096_companion`, `lilygo_techo_*`, `elecrow_thinknode_m1_*` and `lilygo_techo_lite_*` (repeater, companion) |
| `epd` | The 200x200 e-paper of the T-Echo in place of the TFT. Implies `display`. | `lilygo_techo_{repeater,companion}`, `elecrow_thinknode_m1_{repeater,companion}` |
| `epd-192x176` | The T-Echo Lite's e-paper size in place of 200x200. Implies `epd`. The build refuses a board with the other size. | `lilygo_techo_lite_{repeater,companion}` |
| `gps` | GPS receiver driver and duty cycle. | T1, T096, T114, SenseCAP Solar Node P1, Wio Tracker L1, WisMesh Tag, T-Echo, ThinkNode M1 and T-Echo Lite images except KISS; `seeed_t1000e_{companion,repeater}`; ThinkNode M3 images except KISS |
| `uart-companion` | nRF54L15 only: the companion also answers on the UART. | `-dev` images only |
| `debug-awake` | A power-off ends in an awake loop so a probe can attach. | `-dev` images only |
| `rtt` | nRF54L15 only: mirrors the log and the panic cause to RTT. | `-dev` images only |
| `env-sensors` | Environment sensors on I2C (TWIM0): an SHTC3 (RAK1901) and a BME680 (RAK1906), sampled every 60 s. nRF52840 only. | the five `rak4631_*` and the five `seeed_wio_tracker_l1_*` role images (released) |
| `low-battery` | The [low-battery mode](cli.md) of the server roles: the `lowbatt` and `eco` commands, and the hibernation at boot. Implies `eco`. Default. | repeater, room server, sensor |
| `eco` | Eco by hand and the low-battery commands, for a board that cannot read its battery: `set lowbatt on` is refused. | as part of `low-battery` |
| `rs232-bridge` | The repeater's RS232 bridge on the board's UART (uses UARTE0, so not with `gps`). | `repeater_bridge_rs232` images (XIAO nRF52840, RAK3401) |
| `p256-selftest` | On-target P-256 known-answer test image. | never |
| `dev-stats` | Log stack high-water and free RAM periodically. | never |
| `dmg-test` | Bench: corrupts a share of clean received frames into the damaged-frame slot while `dmg` is on, to test recovery (`set dmg.test`, see [cli.md](cli.md#damaged-packets)). Only through `cargo xtask build <board> companion --dmg-test` (nRF52840 companions, one image, files named `<image>-dmg-test`); `build all` never builds it. | never |
| `rx-fix-8b5` | Bench: the SX1262's earlier strong-signal receive fix (register 0x08B5), to compare it with the one in use (0x08A3). Only through `cargo xtask build <board> <companion\|repeater> --rx-fix-8b5` (nRF52840 boards with an SX1262, one image, files named `<image>-rx-fix-8b5`, flashed with `--image`); `build all` never builds it. | never |
| `crypto-v2` | Experimental: the companion's crypto v2 policy over FluxCore-compatible AES-SIV. Only through `cargo xtask build <board> companion --crypto-v2` (nRF52840 companions, one image, files named `<image>-cryptov2`); `build all` never builds it. | never |
| `ext-probe` | Bench: a repeater with the test extension ([extensions.md](extensions.md#the-test-extension)). Only through `cargo xtask build <board> repeater --ext-probe` (XIAO nRF52840 and XIAO nRF54L15). | never |
| `hfxo-always-held` | Hold the high-frequency crystal for the whole run (fallback). | never |
| `button-debug` | T1 button trace on a second USB serial port. Implies `display`. | never |
| `hang-test` | Adds console commands `hang` and `panic` to test boot-loop detection. | nRF54L15 `-dev` images only |
| `off-after-unplug` | Bench use: power-off waits for the USB cable to be pulled. | never |

The nRF52-only features (`display`, `epd`, `gps`, `env-sensors`, `button-debug`, `off-after-unplug`, `qspi`,
`dev-stats`) are compile errors with `nrf54l15`.

### ESP32-S3 features (`fw-esp`)

`cargo xtask` also picks these. `esp32s3` is the chip feature; the board comes from the binary.

| Feature | What it does | In shipped images |
|---|---|---|
| `esp32s3` | The chip. Default. | all |
| `stack-logs`, `quiet-logs`, `info-logs`, `verbose-logs` | The same log sets as on nRF (companions `quiet-logs`; the sensor `stack-logs,info-logs`; `VERBOSE=1` gives `verbose-logs`). | by role |
| `warn-logs` | Compile out INFO, DEBUG and TRACE records in release builds. The console shows warnings and errors, and on every boot the version line and the reset reason (logged at WARN for this), and an OTA activation. About 7.5 KiB smaller than `info-logs` on the repeater, 9 KiB on the uplink images and the observer. Build with `VERBOSE=1` for the full log. | repeater, room server, their `_uplink` and `_bridge_*` images, observer, KISS |
| `light-sleep` | Automatic light sleep between events, gated by the stored `powersaving` setting (esp-rtos idle hook with a wake lock the firmware holds while a reason to stay awake stands; `get pm`). See [Light sleep](differences.md#esp32-s3-light-sleep). | XIAO ESP32-S3 and RAK3112 repeater, room server and sensor images |
| `low-battery` | As on nRF, with the deep sleep of a hibernating node. Implies `eco`. Default. | repeater, room server and sensor, with their `_uplink` and `_bridge_*` images, on the boards that read their battery (Heltec V3, V4 and V4-R8, T-Beam 1W, T-Beam Supreme) |
| `eco` | Eco by hand and the low-battery commands, without a battery reading: `set lowbatt on` is refused. | the same images of the XIAO ESP32-S3, RAK3112 and Station G2 |
| `dev-stats` | Logs heap use and dropped USB chunks every 60 s. A companion with it uses its USB port as a console and works over BLE only. | never |
| `fault-test` | Every boot panics until the fault console runs. | never |
| `dmg-test` | As on nRF (the radio's `dmg-test`). A bench image: `sign` refuses it. | never |
| `ext-probe` | As on nRF, for the XIAO ESP32-S3 repeater. A bench image: `sign` refuses it. | never |
| `unsigned-ota` | For an image of your own with an [extension](extensions.md#building-an-image): lets it build without `EM_OTA_PUBKEY`. It then installs unsigned updates from anyone in range. Bench only. | never |
| `bringup-rak3112` | `bringup_esp` blinks the RAK3112 TX LED. | never |
| `tdeck-ui` | The T-Deck: SPI2 shared by the radio, the ST7789 display and the microSD card, the on-device UI (em-ui and em-app's UI bridge), the keyboard and trackball, a fitted GPS module on UART1, the encrypted card store (em-sdstore) and its age backups (em-age); the role on the PSRAM. Not with `ota-ap`, `wifi`, `companion-wifi` or a bridge. | `lilygo_tdeck_companion` (released) |
| `handheld-ota` | The T-Deck's on-demand WiFi: a station next to BLE (esp-radio coexistence) on its own network thread, started when something asks for it and stopped after (10 minutes idle), with the companion's `wifi.ssid` and `wifi.pwd` (set on the device's Update settings, which also write them to the prefs); the update controller with its web upload page on the station address, the self-update from a URL (`http` and `https`, through MbedTLS) and the Bluetooth upload (`ota`, not the hotspot `ota-ap`; the Bluetooth PIN is set on the device only: `SET_DEVICE_PIN` is disabled; `start ota` and `stop ota` are local only). Without `handheld-hotspot`, `start ota` answers that the build has no OTA. Includes `tdeck-ui`. | as part of `handheld-hotspot` |
| `handheld-hotspot` | `handheld-ota` with a live WPA2 hotspot for the upload page (a fresh key per window), next to BLE and without a reboot; opened from the device's update app or by a local `start ota` (USB console or the app's command line, never a mesh contact). | `lilygo_tdeck_companion` (released) |
| `ui-stress` | Bench only: the T-Deck UI redraws the whole screen without pause and walks through its screens. Includes `tdeck-ui`, `dev-stats`, `verbose-logs` and `sd-bench`. | never |
| `sd-bench` | Bench only: the T-Deck card store logs every backup passphrase and can hex-dump or delete a backup from the USB console. | never (part of `ui-stress`) |
| `lua-apps` | Lua apps on the T-Deck ([Lua apps on the T-Deck](develop/lua-apps.md)). Includes `handheld-ota`. Not with `ota-bench`, whose console presses keys: `--ota-bench` builds without it. `cargo xtask build` also turns on esp-rtos's check for a stack overflow (`ESP_RTOS_CONFIG_SW_TASK_OVERFLOW_DETECTION`). | `lilygo_tdeck_companion` (released) |
| `lua-bench` | Bench only: `lua-apps` with a USB console that opens built-in test apps, hostile ones among them (`cargo xtask build lilygo-tdeck companion --lua-bench`). It never transmits (the radio's `tx-lock`). | never |
| `radio-test` | Needed by the `radio_test_esp` bin, which also needs `EM_TEST_RADIO` (the test channel, which you supply). | never |
| `wifi` | The broker uplink: the WiFi station, TCP/IP stack, SNTP, TLS and the PSRAM heap. Implies `ota`, with the upload page on the station. On the repeater and room server the uplink stays off until `uplink.enable on`. | observer, `repeater_uplink`, `room_server_uplink` |
| `ota` | WiFi OTA updates: the upload page, the signed-package checks and the slot writer. Not for an image by itself. | every image with `ota-ap` or `wifi` |
| `ota-ap` | The OTA hotspot (access point, DHCP server, WPA2 session key) and the OTA mode. Implies `ota`. | companion, repeater, room server, both bridge repeaters |
| `companion-wifi` | The companion's WiFi station and TCP port 5000, next to BLE (esp-radio coexistence). Implies `ota-ap`, `psram`, `esp-radio/coex` and DHCP; the companion's state moves to the PSRAM. No TLS. Never with `wifi`, `rs232-bridge` or `espnow-bridge`. See [companion-wifi.md](companion-wifi.md). | XIAO ESP32-S3 companion |
| `rs232-bridge` | The repeater's RS232 bridge on UART1. Never with `wifi`. | `repeater_bridge_rs232` images |
| `espnow-bridge` | The repeater's ESP-NOW bridge. Implies `ota-ap` (the OTA hotspot; the OTA mode runs no ESP-NOW). Never with `wifi`. | `repeater_bridge_espnow` images |

`dev-stats`, `fault-test` and `dmg-test` are bench features. `cargo xtask` never sets them, and the build
refuses an ELF that holds the `fault-test` text. Dev-only bins `bringup_esp`, `chiptest_esp` and
`radio_test_esp` are never shipped.

### Building one image by hand

`cargo xtask build` runs this for each image. For the XIAO repeater:

```sh
cd fw-nrf
cargo build --release --bin xiao_nrf52840_repeater \
  --no-default-features --features nrf52840,qspi,low-battery,stack-logs,info-logs
```

That gives an ELF in `target/thumbv7em-none-eabihf/release/`. Turning it into a UF2 needs
`llvm-objcopy` and `uf2conv.py` (family `0xADA52840`, the app base from the table above), which is
what `cargo xtask` does. Use it unless you are changing the build.

## Host tests

Run from the repo root, on stable:

```sh
cargo test --locked --workspace
cargo test --locked --manifest-path fw-nrf/host-tests/Cargo.toml --target x86_64-unknown-linux-gnu
cargo test --locked --manifest-path fw-esp/host-tests/Cargo.toml
```

The first covers the CLI, roles and storage logic, with the host simulator (`em-host`) and
`em-conformance`, which replays the golden vectors of `ember-meshcore` into the roles (it reads
`../ember-meshcore/vectors`). The second
covers the hardware-free logic in `fw-nrf/src/pure` (panic marker, reset text, battery maths, flash
windows). The third covers the hardware-free logic of `fw-esp` (`fw-esp/src/pure`) and checks the
partition tables in `fw-esp/partitions/`. Run it from the root, not from `fw-esp`. The ESP32-S3
firmware itself is checked inside `fw-esp`, with the Espressif toolchain ready:
`cargo fmt --check`, `cargo clippy --locked --release --bins -- -D warnings` and
`cargo build --locked --release` (CI builds only `bringup_esp` and `chiptest_esp` this way, and the
images with `cargo xtask build all`). CI also runs `cargo fmt --all --check` and
`cargo clippy --locked --workspace --all-targets --all-features -- -D warnings` on the workspace,
and, in `fw-nrf`, `cargo clippy --locked --lib --bins -- -D warnings` once per chip. `fw-nrf` has no
`--all-targets` or `--all-features` run: its lib and bins have no test targets (they only build for
the chip), and the chip features `nrf52840` and `nrf54l15` cannot be on together. The nRF54L15 run
is `cargo clippy --locked --lib --bins --target thumbv8m.main-none-eabihf --no-default-features
--features nrf54l15,uart-companion,debug-awake -- -D warnings` (and once more with `,rtt` added, and with `lr2021` added for the LR2021 carrier; more feature sets:
[`fw-nrf/README.md`](../fw-nrf/README.md)).

See also [Contributing](develop/contributing.md#gates-before-a-commit) for the full list of checks
before a commit.

### Screen simulator

The T1 / T096 (160x80 colour TFT), T-Echo / ThinkNode M1 (200x200 e-paper) and T-Echo Lite (192x176
e-paper) screens can be rendered to PNG on a
Linux host with the firmware's own drawing code, for the website and for review. Each screen is
written at 1x and at 4x (`@4x`):

```sh
cargo run --manifest-path fw-nrf/host-tests/Cargo.toml --target x86_64-unknown-linux-gnu \
  --example render_screens -- <out-dir>                    # t1-*.png
cargo run --manifest-path fw-nrf/host-tests/Cargo.toml --target x86_64-unknown-linux-gnu \
  --features epd --example render_screens -- <out-dir>     # techo-*.png
cargo run --manifest-path fw-nrf/host-tests/Cargo.toml --target x86_64-unknown-linux-gnu \
  --features epd-192x176 --example render_screens -- <out-dir>     # techo-lite-*.png
```

## Patched crates

Several dependencies are vendored with small patches (littlefs2, embassy-nrf, nrf-mpsl, nrf-sdc,
trouble-host, p256-cortex-m4, curve25519-dalek, smoltcp). See [`vendor/VENDOR.md`](../vendor/VENDOR.md) and
the `PATCHES.md` in each directory.
