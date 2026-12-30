# Porting to a new board

How to add a board to EmberMesh. This page is for a board with a chip and a radio the firmware
already supports:

| Chip | Radio | Status |
|---|---|---|
| nRF52840 | SX1262 | Supported. Several released boards |
| nRF54L15 | SX1262 | Supported (XIAO nRF54L15, flashed over SWD) |
| nRF54L15 | LR2021 | Development and test only (AB Labs XIAO LR2021 carrier, feature `lr2021`) |
| ESP32-S3 | SX1262 | Supported (XIAO ESP32-S3 released, RAK3112 development and test only) |

There is no LR11xx driver in this repository. `em-radio` has the `sx126x` and `lr2021` drivers
only. A new chip or radio is a larger job than this page covers.

Read [Architecture](architecture.md) first. You need the board's schematic, and ZephCore's
devicetree for the board if it has one: EmberMesh copies ZephCore's pin maps and checks every value
against them.

The worked example is the Heltec Mesh Node T096, an nRF52840 board with an SX1262, a power
amplifier, a GPS, a TFT and one button. It is in `fw-nrf/src/boards/heltec_t096.rs`. The XIAO
nRF52840 (`xiao_nrf52840.rs`) is the simpler one to start from.

## Rules before you start

- **Never guess the board when you flash.** Several nRF52840 boards share one flash base, so an
  image for the wrong board passes every check and drives the wrong pins. Give the board name and
  `--serial` every time.
- **Back up before the first flash** of a board that runs other firmware. See
  [flashing.md](../flashing.md).
- **Never write the nRF UICR.** It can lock a chip for good.
- Address boards by `/dev/serial/by-id/*<SERIAL>*`, never `/dev/ttyACMn`.
- A new radio setting needs a legal test channel. Do not hard-code one. Ask for the frequency,
  bandwidth, SF and CR before you transmit. See [Contributing](contributing.md).
- Pins, rails and the TX power limit come from the schematic or from ZephCore's devicetree, never
  from a guess. A wrong rail or PA setting can damage the board.

## What you change

For an nRF52840 board with the name `my_board`, you touch these places. Search the repository for
`heltec_t096` to see every one in a real change.

| Step | File | What |
|---|---|---|
| 1 | `fw-nrf/src/boards/my_board.rs` | The board: `SPEC` and `BoardDef` |
| 2 | `fw-nrf/src/boards/mod.rs` | `pub mod my_board;` under `#[cfg(feature = "nrf52840")]` |
| 3 | `fw-nrf/src/bin/my_board_<role>.rs` | One binary per role, plus `maint` and `wipe` |
| 4 | `fw-nrf/Cargo.toml` | A `[[bin]]` entry per binary |
| 5 | `fw-nrf/build.rs` | The `BINS` table: binary name, chip and app start address |
| 6 | `xtask/src/table.rs` | The board, its names, SoftDevice id and image rows |
| 7 | `xtask/src/cli.rs`, `xtask/src/image.rs` | Help text, `--serial` check, tool image names |
| 8 | `xtask/src/backup/`, `em-backup/`, `em-flashrules/` | Backup layout and flash rules |
| 9 | `.github/scripts/`, `.github/workflows/` | Release asset lists (when the board is released) |
| 10 | `em-web/src/board_page.rs`, `em-web/src/lib.rs` | The web flasher's page for the board, and its status in `BOARD_STATUS` |
| 11 | `docs/`, `README.md` | Board table, flashing notes, differences |

Steps 7 and 8 are easy to forget. The tests in `xtask/src/table.rs` fail when a row is missing, and
that is the cue. The exact files for the T096 are listed by `git grep -n heltec_t096`.

### 1. The board file

`BoardDef` (in `fw-nrf/src/board.rs`) has a `SPEC` constant and a `take` function. `take` receives
every peripheral and returns the board's parts (radio pins, LEDs, battery, display, GPS) and what
is left for the chip layer.

`BoardSpec` holds the facts shared code branches on. The fields that matter most:

- `name` and `manufacturer`: the binary name prefix, and the string `ver` and the app show.
- `lora`: the radio chip (`LoraChipKind::Sx1262`), the TCXO voltage and startup time,
  whether DIO2 drives the RF switch, whether RXEN or TXEN pins exist, `max_power_dbm`, and whether
  the chip uses the DC-DC.
- `lora_nreset`: the radio's reset pin as `(port, pin)`.
- `battery`: the ADC multiplier and how the divider is enabled.
- `ext_flash`: the external flash, if any. `None` if the part is not identified.
- `wake_button`: the button that wakes the chip from System OFF.
- `display`: the screen, if any.
- `nrf_dcdc_reg1`: whether the board has the DC-DC inductor. Set it from the schematic or
  devicetree: without the inductor the chip browns out at boot.
- `off_pins`: pins to drive to a fixed level before System OFF, so they do not draw current: the
  rails, and every LED at its off level (the LED task has stopped by then). A host test
  (`fw-nrf/host-tests/src/off_pins.rs`) checks the LEDs of every board: add the new board there.
- `hibernate_keep`: the pins of `off_pins` that must keep their level while a repeater, room server
  or sensor hibernates on a low battery. Every pin the battery reading needs must be here: the divider's
  switch, and the rail that feeds the divider. Without it the node reads no battery, or a wrong
  one, while it hibernates. The same host test checks a divider that is always on, but it cannot see
  a rail: check that in the schematic. Check the reset pin there too. A press of the reset button
  starts a hibernating node whatever its battery, and a voltage supervisor that pulls the same pin
  looks like a press: on such a board every dip of a low battery would start the node again.
- `default_tx_dbm`: the TX power of a fresh node, when the board sets one.

Write the pin table as a comment at the top of the file, as the existing boards do, and note where
each value comes from.

**Transmit power.** `lora.max_power_dbm` caps `set tx`, the app's set-TX-power command and the
driver. For a board with a power amplifier, read the T096's header comment: the amplifier adds gain
to the chip's setting, so the cap is the chip setting, and a fresh node starts lower
(`default_tx_dbm`). The T096 asserts both values at compile time, so a wrong edit fails the build
instead of overdriving the amplifier. Do the same for any board with an amplifier.

**Parking.** `take` must put every pin in a safe state first: LEDs off, divider enables at their
idle level, amplifier and rails in the order the schematic needs. Use `park` for a pin that stays
fixed. A pin left floating can damage the ADC or the radio.

Options by feature: the display and GPS parts are built only when the features `display` and
`gps` are on. Put them behind `#[cfg(feature = "display")]` and `#[cfg(feature = "gps")]` as the
T096 does. A board without them sets the fields to `None`.

### 3 to 5. Binaries and the memory map

A role binary is four lines:

```rust
//! my_board, companion role.
#![no_std]
#![no_main]

fw_nrf::firmware!(fw_nrf::boards::my_board::MyBoard, Companion);
```

The `maint` and `wipe` tool images call `fw_nrf::maint::run::<MyBoard>()` and
`fw_nrf::wipe::run::<MyBoard>()`. Copy `heltec_t096_maint.rs` and `heltec_t096_wipe.rs`. These tool
images are how backup, restore and the web flasher work on the board, so a board without them
cannot be backed up with `cargo xtask backup`.

Each `[[bin]]` needs `required-features = ["nrf52840"]`, as the others. In `build.rs`, add each
binary to `BINS` with its app start address:

| Bootloader | App start |
|---|---|
| XIAO nRF52840 (SoftDevice S140 7.3.0) | `0x27000` |
| Other nRF52840 boards (S140 6.1.1) | `0x26000` |
| nRF54L15 (no bootloader) | `0` |

An nRF52840 app ends at `0xD0000`. After that come the bond store (`0xD0000`), the `/lfs` volume
(`0xD4000`) and the UF2 bootloader (`0xF4000`). Do not move these: they are shared with ZephCore.
The app base must match the board's real bootloader. A wrong base can make the board refuse the
image, or overwrite the bootloader's data.

### 6. The image table

`xtask/src/table.rs` is the one place that says which images exist. For a new board, add:

- a `Board` variant, and its entries in `Board::ALL` (and the array length), `name()`, `alias()` and
  `sd_fwid()`. `sd_fwid` is the SoftDevice id of the bootloader (`0x00B6` for S140 6.1.1,
  `0x0123` for S140 7.3.0). `parse` accepts the long name and the alias, nothing else.
- the chip, in `img()` (nRF52840 is the default).
- one `img(...)` row per image, in `IMAGES` (and the array length): board, role, binary name, the
  Cargo features, base address, and the flash size target in KiB.

Binary names follow `<board prefix>_<role>`, with `_` in place of `-`: a test checks it.

Choose the features per row. For example `Feature::Gps` for a board with a GPS, `Display` for a
companion with a screen, `Qspi` for a board with an external flash. The table is the only place
that chooses them, except for the low-battery mode: xtask gives it to every repeater, room server and
sensor image. A board that cannot read its battery has to be named in `Board::reads_battery`, so
that its images get only eco by hand. See [building.md](../building.md#features).

Check the result:

```sh
cargo xtask list
cargo xtask build my_board companion
```

`list` prints every image: board, role, binary, chip, base, size target, shipped or debug-only,
and features.

### Size gates

`cargo xtask build` prints each image's flash use and the free RAM before the stack, and warns when
an image is over its target. CI fails on any `WARN` line. The default targets are 560 KiB for a
companion (600 KiB with a screen), 450 KiB for a repeater, 360 KiB for a room server and sensor,
and 240 KiB for a KISS modem. Above 640 KiB the build fails. See
[building.md](../building.md#size-gates).

Do not raise a target to silence a warning. If a board needs more, change the row and say why in
the commit message. `fw-nrf/tools/size_report.py <elf>` lists the largest contributors.

### 7 and 8. Flash and backup rules

The tools refuse an image for the wrong board. They know a board from these tables, so add the
board to each:

- `xtask/src/backup/layout.rs` (the backup layout) and `em-backup/src/layout.rs` (the files in a
  backup). A board with the same layout as the T1 reuses `T1_FILES`.
- `em-flashrules/src/lib.rs` (`BOARDS`): the name, alias, chip and app base for foreign images.
- `em-backup/src/drive.rs`: how the bootloader's `INFO_UF2.TXT` identifies the board. Two boards
  that report the same identity (the RAK3401 and the RAK4631) are told apart only by the name you
  give. Decide which case yours is and write the check.
- `xtask/src/cli.rs`: the `--serial` rule (a USB serial on nRF52840 boards).

Flash tooling changes need a review before merge. Say so in the pull request.

## Test before you flash

From the repo root, on stable:

```sh
cargo test --locked --workspace
cargo test --locked --manifest-path fw-nrf/host-tests/Cargo.toml --target x86_64-unknown-linux-gnu
cargo xtask build all 2>&1 | tee /tmp/xtask.log; ! grep WARN /tmp/xtask.log
```

The workspace tests cover the table (unique rows, bases, names, shipped counts), the backup layout
and the flash rules. The `fw-nrf` host tests cover the pure logic in `fw-nrf/src/pure`. None of
them can test pins. Update the counts the table tests assert when you add images.

For firmware code, also run clippy in `fw-nrf/` once per chip. The full list is in
[Contributing](contributing.md#gates-before-a-commit).

## Test on the hardware

Do these in order, on one board, with a backup. Stop at the first failure.

1. **Bring-up.** Flash the `kiss` or `repeater` image. Open the USB serial port and check that
   `ver` and `board` print the right names. `get radio.active` must show the radio running.
2. **Radio.** Set a preset on a legal test channel, reboot and check `tx_enabled=1 (open)`. Send an
   advert and check that a second node hears it. Start at low power on a board with an amplifier.
3. **Power.** Check `power` (battery reading), the LEDs, `poweroff` and the wake button. Measure
   the current in System OFF: a rail left on shows up here.
4. **Storage.** Reboot and check that the name, radio and contacts survive. Run
   `cargo xtask backup` and `cargo xtask restore` on the board and check the node comes back with
   the same identity.
5. **Companion.** Pair a phone over BLE, run `set name`, receive and send a message, then update
   over the air. See [ota.md](../ota.md).
6. **Options.** Test the GPS, display and buttons the board has, in each role that carries them.
7. **Soak.** Run it for 24 hours with traffic. Watch `get pwrmgt.bootreason` for resets.

Never test with a node you were not told to use. Report anything that differs from ZephCore for
this board in [differences.md](../differences.md#boards), in the same commit.

## From development to released

A new board starts as development and test only: its images are built, never released. The rule is
in `img()` in `xtask/src/table.rs`: the `release` flag excludes the boards named there (today the
RAK3112, the RAK4631 and the AB Labs LR2021 carrier).

To make a board development and test only, add it to that exclusion. To release it:

1. Pass the hardware tests above and a soak.
2. Remove the board from the exclusion in `img()`, and update the table tests.
3. Add the board to the release asset lists: `.github/scripts/collect-assets.sh`,
   `.github/scripts/check_release_consistency.py`, `.github/scripts/release-manifest.py` and the
   board lists in `.github/workflows/release.yml` and `.github/workflows/build.yml`. Search for
   `heltec_t096` in `.github/` to find each one.
4. Check the board's page in `em-web/src/board_page.rs` and its status in `em_web::BOARD_STATUS`.
   An ESP32-S3 board also needs its USB and PSRAM entry in `board_usb` (`em-web/src/lib.rs`). That is
   all the web flasher needs: it lives in the separate `embermesh-rs/flasher` repository and reads
   every board from `em-web`. The `em-web` tests require a marker and a
   declared PSRAM for a new ESP32-S3 board, a `check` text when another one has its flash size and
   PSRAM, and a bootloader USB id that is not serial-only for an nRF52840 board.
5. Update [flashing.md](../flashing.md), the board table in the README and
   [differences.md](../differences.md#boards).

Read `release.yml` and `.github/scripts/` before you release a board: the release workflow
checks the files it publishes against the board table.

## ESP32-S3 boards

An ESP32-S3 board is a module in `fw-esp/src/boards/` (the XIAO ESP32-S3 and the RAK3112 are the
examples) and one binary per role in `fw-esp/src/bin/`, for example
`fw_esp::firmware!(fw_esp::boards::Rak3112, Repeater);`. Each board has a partition table in
`fw-esp/partitions/` with two app slots (`ota_0` and `ota_1`), `otadata`, the bond store and
`/lfs`. The app base is `0x10000`, and an image must fit the smaller `ota_1` slot of the XIAO
(`0x1BC000`) so one image fits either board.

The ESP32-S3 flash tools identify a board by its MAC address and its flash size, and refuse an
image whose file name does not start with the board's prefix. The rows go in the same
`xtask/src/table.rs`, with the chip `Esp32s3`.

An ESP32-S3 board also touches its `[[bin]]` entries in `fw-esp/Cargo.toml`, `fw-esp/build.rs`,
the backup layouts for the partition table and the flash size check. Use `git grep -n rak3112` as
the checklist, as above.

Toolchain and flashing steps are in [building.md](../building.md#esp32-s3-toolchain) and
[flashing.md](../flashing.md#esp32-s3-xiao-esp32-s3-and-rak3112).

## See also

- [Architecture](architecture.md)
- [Contributing](contributing.md)
- `fw-nrf/README.md` and `fw-esp/README.md` in the repository
