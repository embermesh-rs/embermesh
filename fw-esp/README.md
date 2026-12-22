# fw-esp

EmberMesh firmware for the ESP32-S3 boards:

| board | flash | binaries |
|---|---|---|
| Seeed XIAO ESP32-S3 with the Wio-SX1262 | 8 MB | `xiao_esp32s3_{companion,repeater,room_server,sensor,kiss}` |
| RAK3112 | 16 MB | `rak3112_{companion,repeater,room_server,sensor,kiss}` |
| LilyGo T-Deck (development and test only) | 16 MB | `lilygo_tdeck_companion` (feature `tdeck-ui`) |

Each role behaves as the nRF build of the same role: the same CLI, prefs, on-flash files and
companion protocol (crates `embermesh`, `em-app`, `em-radio`). What is specific to the ESP32-S3:

- The wired link is the chip's USB-Serial-JTAG for every role: the servers' console, the KISS
  modem and the companion's USB frames. With no host reading, output is dropped (it never blocks
  the node); see `src/chip/wired.rs`.
- The companion also runs BLE (esp-radio's controller under the vendored TrouBLE host). The
  RAK3112 companion is the XIAO's image on the other board (same features, the same size target),
  for development and test: both boards have the 8 MB PSRAM it is built on, and it needs no
  button. It is untested on hardware.
- The T-Deck companion (feature `tdeck-ui`) has an on-device UI: the ST7789 display shares SPI2
  with the radio (`src/chip/shared_spi.rs`; the radio has priority, the display sends DMA strips),
  the keyboard (I2C) and trackball drive it (`src/tdeck/`), and em-app's UI bridge feeds it from
  the companion role. It has no WiFi and no OTA hotspot.
- No battery reading on any board. The XIAO ESP32-S3 and RAK3112 repeater, room server and sensor images (feature
  `light-sleep`) sleep between events when `powersaving` is on (see below); every other image idles
  the CPU between events. Power-off (`poweroff`) is deep sleep; the XIAO wakes on its button, the
  RAK3112 (no button) on a reset.
- `start dfu` reboots into the ROM download mode, which stays until a reset by EN/RESET, a power
  cycle, or a flashing tool clears it (as the nRF UF2 bootloader also waits for a reset).
- A node with no radio preset does not transmit (`get radio.active` shows `tx_enabled=0 (not
  configured)`) until `set radio ...` and a reboot, as on nRF.

Dev-only images (never shipped): `bringup_esp` logs the reset reason, the chip facts and the free
heap over the USB-Serial-JTAG, then a heartbeat (with `--features bringup-rak3112` it also blinks
the RAK3112 TX LED, GPIO46). `chiptest_esp` checks the boot, retained RAM, entropy, watchdog,
temperature and deep-sleep code; `radio_test_esp` brings the RAK3112 radio up.

## Light sleep (feature `light-sleep`)

The XIAO ESP32-S3 and RAK3112 repeater, room server and sensor images sleep between events (esp-rtos's automatic light sleep
from its idle hook, until the next timer expiry) while the stored `powersaving` setting is on. The
policy is `src/pure/power.rs` (host-tested); `src/power.rs` is the glue: it holds one esp-hal wake
lock while any of these stands, and drops it when none does.

| Reason | Held while |
|---|---|
| `Disabled` | `powersaving` is off, or the first mesh step has not run (the setting is read from the stored prefs after every step) |
| `Window` | 10 minutes after boot and after each user action: the XIAO's user button (GPIO21, a level wait that also wakes the chip) and a byte typed on the USB console |
| `UsbHost` | the USB-Serial-JTAG's start-of-frame counter moves between two samples of the board task (5 s apart): a host has the bus up. The driver's own two wake locks are given up at start (`power::adopt_usb_locks`) |
| `Radio` | the radio is not up yet, is sending, or the receive gate has a frame or a busy channel in progress (`RadioControl::is_busy`, read after every mesh step) |
| `Maintenance` | the OTA mode of this boot, and a halt (reboot or power-off) |

Any esp-hal driver that holds a `WakeLock` for its lifetime keeps the node awake for as long as it
exists: the I2C and UART drivers do, and so do SPI slave, ADC and DMA transfers while they run
(the USB-Serial-JTAG driver too, which `adopt_usb_locks` handles). A sensor driver added to these
images later must not use one of them, or the node never sleeps; `get pm` shows `asleep 0.0%`, and
the board task logs a warning when the policy allows the sleep but a lock is held.

Flash writes and CLI work run to completion inside a mesh step, so they cannot meet a sleep. The
radio's DIO1 is a pulled-down input that waits on its high level: a listening pin ends a light
sleep, and one that is already high rejects the sleep, so an interrupt is neither slept through
nor lost. The radio control pins (NSS, NRESET, RXEN, the TX LED) and SPI2 are not touched by the
sleep code: whether the pads keep their levels through a sleep, and the SPI bus works after it,
is to be confirmed on hardware (below). The CPU stays at 240 MHz while awake.

`get pm` reads the share of time asleep from the CPU cycle counter (it stops while the chip
sleeps) against the system time (esp-hal adds the time asleep to it). The slow RC clock that times
the sleep runs fast (ZephCore measured +170 to +490 ppm): the wall clock gains while the node
sleeps.

Hardware test (a RAK3112 repeater; an awake node of the same image, `powersaving off`, beside it as
the reference; a radio preset from the test channel the owner gives, never a live mesh):

1. Boot, then `get pm` within the window: `> off ...` or `> on ... win <n>s`. `powersaving on`
   replies `on - After <n> s (console window)`.
2. Leave the USB console closed and unplug the cable (power from a supply): after the 10 minutes,
   `get pm` over the mesh (remote admin) shows `asleep` well above 0%; record it for a quiet
   channel and for a busy one.
3. `stats-radio` on both nodes after the same hour: the sleeping node must have heard about the
   same number of packets as the awake one (`recv` and `recv_errors`). Fewer means it was deaf.
4. A transmit after a sleep: an advert (`advert`) from the sleeping node is heard by the
   reference, and the reply to a remote login arrives, in a few attempts, with no reboot.
5. USB: plug the cable into a sleeping node; the console must come up within a few seconds (or
   after one replug). With the console open for longer than the window, the node must stay
   reachable (`get pm` shows no `asleep` growth while the host is attached). Type a character to
   reopen the window after unplugging.
6. XIAO only: a button press reopens the window (`get pm` shows `win`).
7. Check the radio pins did not float: the TX LED (RAK3112, GPIO46) is not lit after a sleep, and
   the node still transmits after the first sleep (a deaf or mute node after the first sleep means
   the pads or SPI2 need holding or restoring around the sleep; report it).
8. Companion over BLE on the RAK3112 (`rak3112_companion`): pair a phone, sync contacts, send and
   receive a message; the companion never sleeps (esp-radio holds the chip awake).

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

The ELF must be the board's own too (`rak3112_repeater`, `station_g2_repeater`,
`heltec_v3_repeater`, `lilygo_tbeam_supreme_repeater`).
Use `--flash-size 16mb` and `partitions/rak3112.csv` for the RAK3112 and the Station G2, and
`partitions/heltec_v3.csv` (8 MB, ZephCore's V3 offsets) for the Heltec V3 and the T-Beam Supreme. The USB-Serial-JTAG drops
output until a host opens the port. Opening it with DTR/RTS toggled resets the chip; a terminal
that opens it with RTS low and DTR high does not (pyserial: set `dtr = True`, `rts = False` before
`open()`). A reset by a flashing tool reads as `Unknown` in `get pwrmgt.bootreason` (ZephCore has
no label for the USB resets either).
