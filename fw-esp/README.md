# fw-esp

EmberMesh firmware for the ESP32-S3 boards:

| board | flash | binaries |
|---|---|---|
| Seeed XIAO ESP32-S3 with the Wio-SX1262 | 8 MB | `xiao_esp32s3_{companion,repeater,room_server,sensor,kiss}` |
| RAK3112 | 16 MB | `rak3112_{repeater,room_server,sensor,kiss}` |
| LilyGo T-Deck (development and test only) | 16 MB | `lilygo_tdeck_companion` (feature `tdeck-ui`) |

Each role behaves as the nRF build of the same role: the same CLI, prefs, on-flash files and
companion protocol (crates `embermesh`, `em-app`, `em-radio`). What is specific to the ESP32-S3:

- The wired link is the chip's USB-Serial-JTAG for every role: the servers' console, the KISS
  modem and the companion's USB frames. With no host reading, output is dropped (it never blocks
  the node); see `src/chip/wired.rs`.
- The companion also runs BLE (esp-radio's controller under the vendored TrouBLE host). The
  RAK3112 has no companion image.
- The T-Deck companion (feature `tdeck-ui`) has an on-device UI: the ST7789 display shares SPI2
  with the radio (`src/chip/shared_spi.rs`; the radio has priority, the display sends DMA strips),
  the keyboard (I2C) and trackball drive it (`src/tdeck/`), and em-app's UI bridge feeds it from
  the companion role. It has no WiFi and no OTA hotspot.
- No battery reading on any board, no light sleep: the CPU idles between events. Power-off
  (`poweroff`) is deep sleep; the XIAO wakes on its button, the RAK3112 (no button) on a reset.
- `start dfu` reboots into the ROM download mode, which stays until a reset by EN/RESET, a power
  cycle, or a flashing tool clears it (as the nRF UF2 bootloader also waits for a reset).
- A node with no radio preset does not transmit (`get radio.active` shows `tx_enabled=0 (not
  configured)`) until `set radio ...` and a reboot, as on nRF.

Dev-only images (never shipped): `bringup_esp` logs the reset reason, the chip facts and the free
heap over the USB-Serial-JTAG, then a heartbeat (with `--features bringup-rak3112` it also blinks
the RAK3112 TX LED, GPIO46). `chiptest_esp` checks the boot, retained RAM, entropy, watchdog,
temperature and deep-sleep code; `radio_test_esp` brings the RAK3112 radio up.

The feature `dev-stats` (dev builds only) logs the heap, the dropped USB chunks and the dropped log
lines every 60 s. A companion built with it runs its USB as a console (so the log can be read) and
is reachable over BLE only.

`fw-esp` is its own Cargo workspace, like `fw-nrf`: it builds only for `xtensa-esp32s3-none-elf`
on the Espressif Rust toolchain, not on the root workspace's stable toolchain.

## Toolchain

```sh
cargo install espup --locked
espup install --targets esp32s3 --toolchain-version 1.97.0.0   # the `esp` rustup toolchain and GCC
. ~/export-esp.sh                            # LIBCLANG_PATH and the Xtensa GCC on PATH
```

The images with the broker uplink (`wifi`: the observer and the `*-uplink` ones) compile MbedTLS
from C with that GCC, so `cmake` and `make` must be installed too; the `libclang` for bindgen is
the one `export-esp.sh` points `LIBCLANG_PATH` at.

`cargo xtask` does not need the `. ~/export-esp.sh` line: it reads the file itself, if it is a
regular file you own that group and others cannot write (`chmod go-w ~/export-esp.sh`). Flashing
and backup also need `espflash` 4 or newer and `esptool` 5 or newer. See
[`docs/building.md`](../docs/building.md#esp32-s3-toolchain).

`rust-toolchain.toml` selects the `esp` toolchain. `.cargo/config.toml` sets the target,
`build-std`, and the C compiler for littlefs2 (`xtensa-esp32s3-elf-gcc -mlongcalls`).

## Build

Run cargo from `fw-esp/`, after `. ~/export-esp.sh`:

```sh
cargo build --release                         # every binary
cargo clippy --release --bins -- -D warnings
```

Host tests of the pure logic (`src/pure`) run on stable, from the repository root:

```sh
cargo test --manifest-path fw-esp/host-tests/Cargo.toml --target x86_64-unknown-linux-gnu
```

## Partition tables

`partitions/<board>.csv` is the ESP-IDF partition table flashed with each image (espflash writes
its own second-stage bootloader and this table). The `bonds` and `lfs` windows sit where ZephCore
keeps its settings NVS and littlefs, so an in-place upgrade from ZephCore keeps `/lfs`. The
firmware checks the table on the chip against its compiled-in windows before it writes; the host
tests check the CSVs against the same constants (`src/pure/partition.rs`).

## Flash and monitor

Build and flash with `cargo xtask` (see `docs/building.md` and `docs/flashing.md`):

```sh
cargo xtask build xiao-esp32s3 repeater
cargo xtask flash xiao-esp32s3 repeater --serial <MAC>
```

The first install over another firmware (Arduino MeshCore, an RNode, anything without our
partition table) needs `--backup <dir>`, a verified `cargo xtask backup` of that node, and usually
`--erase-data` too: our bond and `/lfs` windows then hold the old firmware's bytes, which do not
mount, so the node would run with read-only storage. An in-place upgrade from ZephCore keeps
`/lfs` (identity, prefs, contacts) and needs no erase.

By hand, address the board only by its `/dev/serial/by-id` name (the MAC is in it), never by
`/dev/ttyACMn`:

```sh
espflash flash --chip esp32s3 --flash-size 8mb \
  --port /dev/serial/by-id/usb-Espressif_USB_JTAG_serial_debug_unit_<MAC>-if00 \
  --partition-table partitions/xiao_esp32s3.csv \
  target/xtensa-esp32s3-none-elf/release/xiao_esp32s3_repeater
```

Use `--flash-size 16mb` and `partitions/rak3112.csv` for the RAK3112. The USB-Serial-JTAG drops
output until a host opens the port. Opening it with DTR/RTS toggled resets the chip; a terminal
that opens it with RTS low and DTR high does not (pyserial: set `dtr = True`, `rts = False` before
`open()`). A reset by a flashing tool reads as `Unknown` in `get pwrmgt.bootreason` (ZephCore has
no label for the USB resets either).
