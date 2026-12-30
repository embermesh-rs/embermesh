# fw-nrf

EmberMesh firmware for the nRF52840 boards (Seeed XIAO nRF52840 + Wio-SX1262, Heltec Mesh Node T1, RAK3401 + RAK13302 1 W booster, LilyGo T-Echo, Heltec Mesh Node T096, RAK4631 WisBlock core, Seeed T1000-E, and, not yet tested on hardware, Seeed SenseCAP Solar Node P1, Heltec Mesh Node T114, Seeed Wio Tracker L1, RAK WisMesh Tag, Elecrow ThinkNode M3, Elecrow ThinkNode M1 and LilyGo T-Echo Lite) and the Seeed XIAO nRF54L15.
A separate firmware workspace (targets `thumbv7em-none-eabihf` for the nRF52840, `thumbv8m.main-none-eabihf` for the nRF54L15), excluded from the embermesh
workspace.

| Path | What |
|---|---|
| `src/lib.rs` | `early_init`, `run` (the boot order), the `firmware!` macro, board and fault-console tasks |
| `src/chip/` | The chip facade (`mod.rs`) and the code shared by every chip: flash bridge and regions, retained RAM, panic and halts, WDT, radio and BLE bring-up. `src/chip/nrf52/` is the nRF52840 half (interrupts, `soc` registers, MPSL/SDC parts, RNG, SAADC, MPU guard, USB `wired`, QSPI `ext`, GPS, displays, `layout`); `src/chip/nrf54l/` is the nRF54L15 half; exactly one chip feature (`nrf52840` or `nrf54l15`) must be on |
| `src/pure/` | hardware-free logic (panic marker, reset text, battery math, flash windows, blink phase) |
| `src/board.rs`, `src/boards/` | `BoardSpec`, `BoardDef`, `NrfBoard`, LED task; one module per board (`xiao_nrf52840`, `heltec_t1`, `heltec_t096`, `rak3401_1w`, `lilygo_techo`, `rak4631`, `seeed_t1000e`, `seeed_sensecap_solar`, `heltec_t114`, `seeed_wio_tracker_l1`, `rak_wismesh_tag`, `elecrow_thinknode_m3`, `elecrow_thinknode_m1`, `lilygo_techo_lite`, `xiao_nrf54l15`; pins checked against the ZephCore devicetrees) |
| `src/bin/` | one binary per board and role, plus `bringup` (dev only) |
| `build.rs`, `memory_x.rs` | per-binary `memory.x` (app start 0x27000 XIAO, T1000-E, SenseCAP Solar Node P1 and Wio Tracker L1, 0x26000 T1, T096, T114, RAK3401 1 W, T-Echo, RAK4631, WisMesh Tag, ThinkNode M3 and M1 and T-Echo Lite, end 0xD0000; the main stack at the top of RAM: 24 KiB, companions 32 KiB on the nRF52840 and 27 KiB on the nRF54L15), version, build date and epoch |
| `../xtask/` | `cargo xtask` (run from the repo root): the board and role table, builds `out/<bin>.{elf,bin,uf2}` for the nRF52840 images and `out/<bin>.{elf,hex}` for the nRF54L15 images, checks the load range, prints the size report, flashes |
| `tools/` | nRF54L15 SWD tools (`nrf54-{backup,flash,recover}.sh`, `elf-guard.py`, `words2bin.py`) and their tests; see `docs/flashing.md`. Also `check_uf2.py` (UF2 family, base and limit; run by `cargo xtask`), `size_report.py <elf>` (largest flash and RAM contributors) and `profile_variants.sh` |
| `host-tests/` | host-side unit tests of `src/pure` |

```sh
# from the repo root:
cargo xtask build all [--bringup] [--p256-selftest] [--bringup-nrf54] [--p256-selftest-nrf54]   # images and the size report (17 nRF52840 UF2 images plus 5 nRF54L15 ELF/hex images)
ONLY="xiao_nrf52840_companion" cargo xtask build all   # build only the named images
cargo xtask list                  # the board and role table
cargo xtask build rak companion   # one image; add --dev for an nRF54L15 `-dev` image
cargo xtask flash rak companion --serial <SERIAL>   # nRF52840: UF2 drive, --serial required;
                                  # nRF54L15: tools/nrf54-flash.sh, --serial is an optional probe selector
cargo build --release          # all binaries
# Lints. `--all-targets` and `--all-features` do not work here: the lib and the bins have no test
# targets (they only build for the chip), and `nrf52840` and `nrf54l15` cannot be on together
# (chip/mod.rs refuses it). Use one feature set per chip:
cargo clippy --lib --bins -- -D warnings                                   # nRF52840 (default features)
cargo clippy --lib --bins --features p256-selftest -- -D warnings
cargo clippy --lib --bins --features display,gps,button-debug,dev-stats -- -D warnings   # T1 extras
cargo clippy --lib --bins --features epd,dev-stats -- -D warnings                          # T-Echo and ThinkNode M1 extras
cargo clippy --lib --bins --features epd-192x176,gps -- -D warnings                        # T-Echo Lite extras
cargo clippy --lib --bins --features env-sensors -- -D warnings                            # RAK4631 and Wio L1 sensors
cargo clippy --lib --bins --features gps,env-sensors -- -D warnings                        # GPS and sensors
cargo clippy --lib --bins --features nrf52840,lr1110,gps -- -D warnings                    # T1000-E, ThinkNode M3 (LR1110)
cargo clippy --lib --bins --target thumbv8m.main-none-eabihf --no-default-features \
    --features nrf54l15,uart-companion,debug-awake -- -D warnings        # nRF54L15
cargo clippy --lib --bins --target thumbv8m.main-none-eabihf --no-default-features \
    --features nrf54l15,uart-companion,debug-awake,rtt -- -D warnings    # nRF54L15, RTT log
# from the embermesh root, not fw-nrf (fw-nrf/.cargo is the nightly thumb config):
#   cargo test --manifest-path fw-nrf/host-tests/Cargo.toml --target x86_64-unknown-linux-gnu
```

Toolchain: the firmware builds on the pinned nightly of `rust-toolchain.toml` (rust-src,
llvm-tools, thumbv7em-none-eabihf). The nRF52840 is built for `targets/thumbv7em-none-eabihf.json`, the
compiler's target of that name without the frame pointer; `tools/target_spec.py` makes it from the
compiler's own (docs/building.md). `.cargo/config.toml` adds, for release builds only,
`-Zlocation-detail=none`, `-Zfmt-debug=none` (`{:?}` prints nothing), `panic = "immediate-abort"` and
build-std (`core`, `alloc`, `optimize_for_size`); the release profile has no debug info. A release panic is
a `udf` trap, which the HardFault handler records as `fault`; the MPSL assert, the SDC fault, a failed bond
erase and a failed entropy source record their own label first (`embermesh_fault_hook`). Debug
builds keep the panic message. The host crates stay on stable.

Cargo features: exactly one chip feature, `nrf52840` (default) or `nrf54l15`, and `dev-stats`
(periodic stack high-water log line). `env-sensors` (nRF52840 only; enabled by `cargo xtask` for the
five `rak4631` role images) adds the WisBlock I2C sensor task (TWIM0, P0.13 SDA, P0.14 SCL; RAK1901
SHTC3 and RAK1906 BME680, drivers in `em-sensors/`). `display` (enabled by `cargo xtask` for the T1 and T096 companions and the
T-Echo) adds the display driver and UI. `lr1110` (nRF52840 only; enabled by `cargo xtask` for the
`seeed_t1000e` companion and repeater, the `bringup_t1000e` image and the
`elecrow_thinknode_m3` node roles) builds the LR1110 radio driver in place of the SX126x one. The full list is in `docs/building.md`.
`button-debug` (implies `display`; never in shipped images) logs raw button edges and gestures and
streams a trace on a second USB CDC port. `p256-selftest` is built only by
`cargo xtask build all --p256-selftest`. `hang-test` is TEST ONLY and never in a shipped image (`cargo xtask` enables it only in the nRF54L15 `-dev` images): the
console gets `hang` (wedges the mesh loop; the 30 s watchdog resets) and `panic`, to exercise the
boot-loop detection on hardware.

## Log levels and flash size

- Release companion images are built with the `quiet-logs` feature (`log/release_max_level_off`:
  every record, WARN and ERROR included, is compiled out; nothing user-visible reads companion logs, and
  fault/boot-reason reporting does not go through `log`; about 36 KB saved):
  records below WARN are compiled out (about 15 KiB). Repeaters keep INFO for the USB console.
  `release_max_level_*` only applies when `debug_assertions` are off, so `cargo build` (dev) keeps
  every log.
- `VERBOSE=1 cargo xtask build all` builds release images with the `verbose-logs` feature instead: all
  records compiled in and the DEBUG level at run time. Use it for a companion with full logs, since
  a plain debug companion does not fit the slot. Do not enable both features.

- Companion release images are also built `--no-default-features --features nrf52840,quiet-logs`:
  the default feature `stack-logs` (the `log` features of trouble-host, nrf-sdc and nrf-mpsl) is off
  there, about 0.6 KB per image. Companion logs are not routed to USB, so nothing readable is lost;
  repeaters and plain `cargo build` keep `stack-logs`. (Compiling out WARN and ERROR too would save
  about 36 KB per companion; not done: it removes every companion diagnostic from release builds.)

## Size targets

`cargo xtask build` prints each image's flash use (its ELF load range) and warns above the image's target;
CI fails the job on any `WARN` line. Targets: companion 560 KiB, repeater 450 KiB, room server and
sensor 360 KiB, KISS 240 KiB. The table `IMAGES` in `xtask/src/table.rs` holds each image's target;
an image can differ from its role: `heltec_t1_companion` (display driver, UI and GPS task) has 600 KiB. Above 640 KiB the build fails for every image (`--target-kib` and `--fail-kib` replace the gates, for testing them). RAM: companions need 16 KiB, servers 64 KiB
free below the stack.

## GPS page (Heltec T1, features `display` and `gps`)

`display::connect_gps()` (called when the display task is spawned) registers `em_app::gps` with the
UI. The GPS page shows on/off, state (searching, fix, standby), satellites, last fix age, next search,
position (4 decimals) and UTC (to the minute). A long press on the page or four taps switch the
receiver through `em_app::gps::set_on`, and the choice is saved in the prefs. The UI redraws when the
published state changes; position and time are cut to what the page shows, so a jittering fix does
not redraw every second.

## RAK3401 + RAK13302 1 W (`rak3401_1w_{repeater,companion}`)

Pins, rails and the TX power rule are in `src/boards/rak3401_1w.rs`. The SX1262 drives a ~1 W PA, so
the board's `max_power_dbm` is 22 (ZephCore's value) and `set tx` refuses more. P0.09/P0.10 (BUSY,
DIO1) need `UICR.NFCPINS` = 0; the firmware programs it once if needed (no erase). The factory
firmware may leave the board running its Arduino app: send a 1200-baud touch, then flash over the
bootloader's serial DFU (`adafruit-nrfutil dfu serial`, `--sd-req 0xB6`), since the bootloader
shows no UF2 drive in that mode.
