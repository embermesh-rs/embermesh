<p align="center">
  <img src="assets/logo/embermesh-icon.svg" alt="" width="96" height="96">
</p>
<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/logo/embermesh-wordmark-dark.svg">
    <img src="assets/logo/embermesh-wordmark-light.svg" alt="EmberMesh" width="360">
  </picture>
</p>

# EmberMesh

Rust firmware for MeshCore mesh radio nodes, built on Embassy. It is a port of ZephCore (the Zephyr build of MeshCore) and stays compatible with
ZephCore's on-air protocol, phone-app protocol, files and CLI. A node running ZephCore can be
upgraded in place and keeps its identity, contacts and settings, and can be put back.

Roles: **companion** (phone app over BLE or USB), **repeater**, **room server**, **sensor**,
**KISS modem**, and on the ESP32-S3 boards the **observer** (hears the mesh and publishes each
packet as JSON to an MQTT broker over WiFi; ZephCore-compatible; released for the XIAO ESP32-S3; see
[docs/observer.md](docs/observer.md)). Separate **bridge repeater** images join two repeaters over
a serial cable (RS232) or ESP-NOW. They are not in the releases yet: build them yourself (see
[docs/bridges.md](docs/bridges.md)).

> [!NOTE]
> This firmware is written mostly by AI (Claude, from Anthropic) and heavily directed by a human, who
> decides what gets built, reviews the result and tests it on real radios.

## Supported boards

| Board | Chip | Radio | Roles | Flash with |
|---|---|---|---|---|
| Seeed XIAO nRF52840 + Wio-SX1262 | nRF52840 | SX1262 | all five | UF2 |
| Heltec Mesh Node T1 | nRF52840 | SX1262 | all five | UF2 |
| LilyGo T-Echo | nRF52840 | SX1262 | all five | UF2 |
| RAK3401 + RAK13302 1 W | nRF52840 | SX1262 | companion, repeater | UF2 |
| RAK4631 WisBlock core | nRF52840 | SX1262 | all five, with RAK1901 and RAK1906 sensor support | UF2 |
| Heltec Mesh Node T096 | nRF52840 | SX1262 + KCT8103L PA/LNA | all five | UF2 |
| Seeed T1000-E | nRF52840 | LR1110 (GPS: Airoha AG3335) | companion (no screen), repeater | UF2 |
| Seeed SenseCAP Solar Node P1 | nRF52840 | SX1262 (GPS: Quectel L76KB) | all five | UF2. Untested on hardware: released, marked Untested |
| Heltec Mesh Node T114 | nRF52840 | SX1262 (GPS on the header) | all five, headless (the screen stays off) | UF2. Untested on hardware: released, marked Untested |
| Seeed Wio Tracker L1 (and L1 Pro; not the L1 1W) | nRF52840 | SX1262 (GPS: Quectel L76KB) | all five, headless (the screen stays off), with RAK1901 and RAK1906 sensor support on the Grove port | UF2. Untested on hardware: released, marked Untested |
| RAK WisMesh Tag | nRF52840 | SX1262 (GPS: AT6558R) | all five | UF2. Untested on hardware: released, marked Untested |
| Elecrow ThinkNode M3 | nRF52840 | LR1110 (with GPS) | all five (no screen) | UF2. Untested on hardware: released, marked Untested |
| Elecrow ThinkNode M1 | nRF52840 | SX1262 (GPS on hardware V1.0 only) | all five, with the e-paper screen | UF2. Untested on hardware: released, marked Untested |
| LilyGo T-Echo Lite | nRF52840 | SX1262 (GPS: optional L76K module) | all five, with the e-paper screen | UF2. Untested on hardware: released, marked Untested |
| Seeed XIAO nRF54L15 + Wio-SX1262 | nRF54L15 | SX1262 | all five | SWD (`probe-rs` and the scripts in `fw-nrf/tools/`) |
| Seeed XIAO ESP32-S3 + Wio-SX1262 | ESP32-S3 | SX1262 | all five, the observer, and repeater and room server with the MQTT uplink | `cargo xtask flash` over USB (`espflash`) |
| RAK3112 (ESP32-S3 module of the RAK3312 core) | ESP32-S3 | SX1262 | companion, repeater, room server, sensor, KISS, observer | Released, marked Untested (little hardware testing; expect bugs) |
| Heltec WiFi LoRa 32 V3 | ESP32-S3 | SX1262 | companion, repeater, room server, sensor, KISS, observer | Released, marked Untested; its USB port is a CP2102 bridge: `cargo xtask` needs `--port` besides `--serial` |
| Heltec WiFi LoRa 32 V4 | ESP32-S3 | SX1262 + PA/LNA | companion, repeater, room server, sensor, KISS, observer | Released, marked Untested (little hardware testing; expect bugs) |
| Heltec WiFi LoRa 32 V4-R8 | ESP32-S3 | SX1262 + KCT8103L PA/LNA | companion, repeater, room server, sensor, KISS, observer | Released, marked Untested (little hardware testing; expect bugs) |
| LilyGo T-Beam 1W | ESP32-S3 | SX1262 + 1 W PA, PA fan | companion, repeater, room server, sensor, KISS, observer, and repeater and room server with the MQTT uplink | `cargo xtask flash` over USB |
| B&Q Station G2 | ESP32-S3 | SX1262 + PA | companion, repeater, room server, sensor, KISS, observer, and repeater and room server with the MQTT uplink | Released, marked Untested (not tested on hardware yet; expect bugs) |
| LilyGo T-Beam Supreme (SX1262 only) | ESP32-S3 | SX1262 | companion, repeater, room server, sensor, KISS, observer | Released, marked Untested (not tested on hardware yet; expect bugs) |
| LilyGo T-Deck | ESP32-S3 | SX1262 | companion, used on its own screen and keyboard, with Lua apps | Released, marked Untested (expect bugs) |

The RAK4631 images read WisBlock environment sensors: a RAK1901 (SHTC3: temperature, humidity) and
a RAK1906 (BME680: temperature, humidity, pressure, altitude, gas resistance), as telemetry for
requesters with the environment permission. Neither sensor has run on hardware. The RAK4631 and
RAK3401 report the same identity to the stock bootloader: use the full board name `rak4631` (`rak`
is the RAK3401) and check `--serial`.

The T1000-E has no screen and its radio is an LR1110, not an SX1262. Use the board name
`seeed-t1000e` (alias `t1000e`); see [docs/flashing.md](docs/flashing.md#seeed-t1000-e)
and [docs/differences.md](docs/differences.md#boards).

The SenseCAP Solar Node P1 (`seeed-sensecap-solar`, alias `solar-p1`) is a XIAO nRF52840 on a
solar carrier and keeps contacts and channels on the XIAO's QSPI flash, as ZephCore does; its
bootloader reports the XIAO's identity, so check `--serial`. The Heltec Mesh Node T114
(`heltec-t114`, alias `t114`) runs headless: its TFT stays off. See
[docs/flashing.md](docs/flashing.md#seeed-sensecap-solar-node-p1-and-heltec-t114-untested) and
[docs/differences.md](docs/differences.md#boards).

The Seeed Wio Tracker L1 (`seeed-wio-tracker-l1`, alias `wio-l1`) and the RAK WisMesh Tag
(`rak-wismesh-tag`, alias `wismesh-tag`) run headless too. **Do not flash a Wio Tracker L1 1W**: it
is a different product, not supported, and its bootloader likely looks the same as the L1's. The
WisMesh Tag's UF2 drive is labelled `RAK4631`, but it is not a RAK4631. See
[docs/flashing.md](docs/flashing.md#seeed-wio-tracker-l1-and-rak-wismesh-tag-untested).

The Elecrow ThinkNode M3 (`elecrow-thinknode-m3`, alias `m3`) has no screen and an LR1110 radio.
Its stock bootloader's identity is not known yet; see
[docs/flashing.md](docs/flashing.md#elecrow-thinknode-m3-untested).

The Elecrow ThinkNode M1 (`elecrow-thinknode-m1`, alias `m1`) has the T-Echo's screen, front light
and flash, and a buzzer. Its GPS works on hardware V1.0; V2.0 has another receiver and runs without
a GPS. See [docs/flashing.md](docs/flashing.md#elecrow-thinknode-m1-untested).

The LilyGo T-Echo Lite (`lilygo-techo-lite`, alias `techo-lite`) is not a T-Echo: the pins and the
screen (192x176) differ. **Do not flash T-Echo images or the T-Echo's bootloader on it.** See
[docs/flashing.md](docs/flashing.md#lilygo-t-echo-lite-untested).

The Heltec Mesh Node T096 images use the T1's screen UI (one button, no buzzer) and GPS. Its front
end adds gain to the radio's setting: a new node starts at 9 dBm, and `set tx` stops at 22 dBm
(about 28 dBm out), as in ZephCore and MeshCore; see
[docs/flashing.md](docs/flashing.md#heltec-t096).

The Heltec WiFi LoRa 32 V3, V4 and V4-R8 run headless (the display stays off), with no GPS and no
light sleep. One V4 image serves the V4.2 and the V4.3. The V3 and V4 companions have BLE only; the
V4-R8 companion also has the companion's WiFi. A new V4 or V4-R8 starts at 10 dBm and `set tx` stops
at 22 dBm (about 28 dBm out). Do not put a V4 image on a V4-R8 or the reverse. See
[docs/flashing.md](docs/flashing.md#heltec-wifi-lora-32-v3-heltec-v3-cp2102-port) and
[docs/differences.md](docs/differences.md#boards).

The LilyGo T-Beam 1W is tested on hardware as a companion; its other roles, running from a battery
and the fan under a long, hot transmission are not confirmed. It runs headless, without the GPS. Its
PA fan follows the PA's thermistor and runs for a transmission only when the PA is already warm
(`get fan`, `set fan`). A new node starts at
10 dBm and `set tx` stops at 22 dBm (about 32 dBm out). See
[docs/flashing.md](docs/flashing.md#lilygo-t-beam-1w) and
[docs/differences.md](docs/differences.md#boards).

The B&Q Station G2 runs headless, without the GPS or a battery reading. Its PA runs only from a
15 V USB-C PD source or a 9 to 19 V supply, according to resellers. A new node starts at 7 and
`set tx` stops at 19; this is the radio's drive level, not the antenna power (about 27 and 35 dBm
out). Always connect an antenna. See [docs/flashing.md](docs/flashing.md#bq-station-g2).

The LilyGo T-Beam Supreme is supported with the SX1262 only, not the LR1121. It runs without its
screen, GPS, SD card and sensors. It has no companion WiFi and no uplink images. See
[docs/flashing.md](docs/flashing.md#lilygo-t-beam-supreme).

The nRF54L15 and ESP32-S3 ports are the newest. Back up the node before you flash it, and read the
status note in [docs/flashing.md](docs/flashing.md#xiao-nrf54l15-swd) and the
[ESP32-S3 steps](docs/flashing.md#esp32-s3-xiao-esp32-s3-and-rak3112). ESP32-S3 images need the
Espressif toolchain; `cargo xtask build all --no-esp` skips them
([docs/building.md](docs/building.md#esp32-s3-toolchain)).

## Quick start

1. **Build** the images (needs a Rust toolchain, `clang` and `python3`; the MeshCore `uf2conv.py` is
   vendored in `vendor/meshcore/`; details in [docs/building.md](docs/building.md)):

   ```sh
   cargo xtask build all
   ```

   This works on Linux and Windows ([what Windows needs](docs/building.md#windows); on
   Windows only a Heltec T1 has been tested so far). Images are written to `fw-nrf/out/` (ESP32-S3: `fw-esp/out/`). `cargo xtask list` shows every board, role and image;
   `cargo xtask build <board> <role>` builds one, for example `cargo xtask build xiao repeater`.
2. **Flash.** For an nRF52840 board, run
   `cargo xtask flash <board> <role> --serial <SERIAL>`. `--serial` is required: it is the board's
   USB serial from `/dev/serial/by-id/`, and the command never guesses a board. Or put the board in
   the UF2 bootloader (a 1200-baud touch on its USB serial port, or double-tap reset) and copy
   `fw-nrf/out/<board>_<role>.uf2` to the drive that appears. In a terminal you can leave out `--serial`
   (xtask lists the connected boards and asks which), or run `cargo xtask` for a menu that builds and
   flashes. Do not erase the whole chip. The XIAO
   nRF54L15 is flashed over SWD (`cargo xtask flash xiao54 <role>`, after a backup). An ESP32-S3 board
   is flashed with `cargo xtask flash <board> <role> --serial <MAC>` (the board's MAC address); a node
   that runs another firmware also needs `--backup <dir>`. **An ESP32-S3 image you build without your
   own key accepts firmware from anyone in WiFi range while its update hotspot is open**: read
   [Dev builds](docs/flashing.md#dev-builds-accept-updates-from-anyone) first. Per-board steps:
   [docs/flashing.md](docs/flashing.md).
3. **Set your radio preset.** A new node listens but does not transmit until you choose a preset,
   because the build default may be illegal where you are:

   ```text
   set radio <freq>,<bw>,<sf>,<cr>
   reboot
   get radio.active
   ```

   `get radio.active` should show `tx_enabled=1 (open)`. The companion app's radio settings do the
   same. A node upgraded in place from ZephCore keeps its saved preset and transmits at once. The
   KISS modem stores no preset: the host sends `SET_RADIO` after every boot.
4. **Secure it.** Set an admin password on repeaters, room servers and sensors
   (`password <new>`). Pair the phone with the BLE PIN `123456`, and change it from the app.

## Documentation

| Page | For |
|---|---|
| [docs/building.md](docs/building.md) | Toolchains (stable for the host, a pinned nightly for nRF firmware, the Espressif toolchain for ESP32-S3), `cargo xtask`, the `ONLY` filter, features |
| [docs/flashing.md](docs/flashing.md) | Flashing each board, backup, restore and recovery for the nRF52840 boards, the nRF54L15 and the ESP32-S3 boards |
| [docs/ota.md](docs/ota.md) | Updating firmware over the air (BLE DFU on nRF52840, WiFi on ESP32-S3), and signing releases |
| [docs/cli.md](docs/cli.md) | Every CLI command and setting, with ZephCore parity notes |
| [docs/bridges.md](docs/bridges.md) | Repeater bridges (RS232 and ESP-NOW): wiring, `bridge.*` commands, security, limits |
| [docs/companion-wifi.md](docs/companion-wifi.md) | Serving the phone app over WiFi (TCP) on the XIAO ESP32-S3 companion: setup, security, limits |
| [docs/observer.md](docs/observer.md) | Setting up the observer: WiFi, MQTT, TLS and the CA, what it publishes |
| [docs/guides/lua-apps.md](docs/guides/lua-apps.md) | T-Deck: opening Lua apps from the microSD card, what each permission lets an app do, closing and deleting; your first app |
| [docs/migrating-from-zephcore.md](docs/migrating-from-zephcore.md) | Upgrading a ZephCore node in place, and going back |
| [docs/extensions.md](docs/extensions.md) | Adding features to the repeater in your own firmware image (the interface only; nothing calls it yet) |
| [docs/differences.md](docs/differences.md) | What differs from ZephCore and MeshCore |
| [AGENTS.md](AGENTS.md) | Contributor rules: commits, gates, hardware safety |
| [fw-nrf/README.md](fw-nrf/README.md) | The nRF firmware crate, for contributors |
| [fw-esp/README.md](fw-esp/README.md) | The ESP32-S3 firmware crate, for contributors |
| [vendor/VENDOR.md](vendor/VENDOR.md) | Patched third-party crates |

The MeshCore protocol library lives in the sibling repository
[`ember-meshcore`](https://github.com/embermesh-rs/ember-meshcore); this repository expects it checked
out next to it (`../ember-meshcore`), see [docs/building.md](docs/building.md).

## Repository layout

| Path | What |
|---|---|
| `embermesh/` | Roles, CLI, prefs and the transmit guard (no hardware access) |
| `em-radio/` | Radio drivers |
| `em-sensors/` | I2C environment sensor drivers (SHTC3 and BME680) |
| `em-app/` | Storage, BLE, USB and companion link, clock |
| `em-host/` | Host simulator and test scenarios |
| `em-conformance/` | Replays the `ember-meshcore` golden vectors into the roles, CLI and prefs |
| `em-flashrules/` | The checks `cargo xtask flash --foreign` applies to firmware not built here (`no_std`, no I/O) |
| `fw-nrf/` | nRF52840 and nRF54L15 firmware (separate workspace, pinned nightly) |
| `fw-esp/` | ESP32-S3 firmware (separate workspace, Espressif `esp` toolchain) |
| `vendor/` | Vendored and patched crates, and MeshCore's `uf2conv.py` (`vendor/meshcore/`) |
| `tests/` | HIL scripts and the test catalog |

## Tests

From the repo root, on stable Rust:

```sh
cargo test --locked --workspace
cargo test --locked --manifest-path fw-nrf/host-tests/Cargo.toml --target x86_64-unknown-linux-gnu
cargo test --locked --manifest-path fw-esp/host-tests/Cargo.toml
```

The hardware-in-the-loop scripts in `tests/hil/` transmit, so they need a test channel that is legal
in your region and is not your live mesh. They have no default: pass `--test-radio
FREQ_MHZ,BW_KHZ,SF,CR` or set `EMBERMESH_TEST_RADIO` to the same, or they exit with an error.

```sh
EMBERMESH_TEST_RADIO="<freq>,<bw>,<sf>,<cr>" python3 -I tests/hil/kiss/kiss_host.py --serial-substr <SERIAL>
```

## License

MIT. See [LICENSE](LICENSE).

## Versioning

The firmware version is `<upstream MeshCore version>.<EmberMesh revision>`, currently v1.19.0.1 (MeshCore 1.19.0, revision 1). It is defined once in `embermesh/src/version.rs`. A pre-release adds its number, as v1.19.0.1-rc.8. Cargo package versions stay at semver 0.1.0.
