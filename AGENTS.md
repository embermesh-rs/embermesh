# AGENTS.md

Rules for AI coding agents and human contributors in `embermesh`, the Rust firmware for MeshCore
nodes (nRF52840, nRF54L15 and ESP32-S3). Each rule is meant to be checkable. The reason follows where it is
not obvious.

## Layout

- Check out `ember-meshcore` beside this repo: `<workspace>/embermesh` and `<workspace>/ember-meshcore`.
  The crates depend on `../../ember-meshcore`. CI uses the ref in `.github/ember-meshcore-ref`.
- Root workspace (stable Rust): `embermesh`, `em-radio`, `em-app`, `em-host`, `em-conformance`, `em-maint`, `em-flashrules`, `em-backup`, `em-web`, `em-sensors`, `em-lua`, `em-appkit`, `xtask`.
  `em-lua` (the runtime for untrusted Lua apps: patched Lua in C from `vendor/lua`, with its
  `unsafe` kept in `src/ffi.rs`) must also build for the ESP32-S3 (below). On the T-Deck,
  `fw-esp/src/tdeck/apps.rs` runs it (feature `lua-apps`, in the T-Deck companion only). Its fuzzer
  is `em-lua/fuzz/run.sh`; run it after a change to the C code, also in 32 bits as on the chip
  (`EM_FUZZ_TARGET=i686-unknown-linux-gnu`), and then the crate's tests too: `cargo +nightly test
  -Zbuild-std --target i686-unknown-linux-gnu -p em-lua` (needs the nightly's `rust-src`).
  `em-appkit` (the rules for Lua apps on the card: `APP.CFG`, hash, approvals, saved data, call
  numbers) must stay `no_std` without `unsafe`, hardware or UI, and build for the ESP32-S3 too.
  `em-flashrules` (the rules for flashing foreign images) must stay `no_std` and do no I/O, so it
  can build for the web flasher (`wasm32-unknown-unknown`, built in CI).
- `fw-nrf/` is a separate workspace on the nightly pinned in `fw-nrf/rust-toolchain.toml`. Run
  firmware `cargo` commands from `fw-nrf/`, host commands from the repo root. Reason: `fw-nrf/.cargo`
  sets the thumb target and nightly flags, so a host `cargo test` there fails.
- `fw-esp/` is a third workspace, on the Espressif `esp` toolchain (Rust 1.97, from `espup`). Run
  firmware `cargo` commands from `fw-esp/`. Its host tests run from the repo root (below).
- `vendor/` holds patched third-party crates. `docs/` holds the user documentation.

## Build and flash

Use `cargo xtask`. Do not hand-roll builds or UF2 copies.

```sh
cargo xtask list                                  # the image table
cargo xtask build <board> <role> [--dev]          # one image; --dev is nRF54L15 only
cargo xtask build all                             # every shipped image, with size gates
cargo xtask build all --no-esp                    # without the ESP32-S3 images (no Espressif tools)
cargo xtask flash <board> <role> --serial <SERIAL> # builds an image that is missing or of another version; --build always builds
cargo xtask sign <file.ota>... --key-file <path>  # ESP32-S3 OTA packages; see "OTA keys and signing"
cargo xtask ota-keygen <dir>                      # a new OTA signing key, outside any git tree
```

- Boards: `xiao-nrf52840` (`xiao`), `heltec-t1` (`t1`), `rak3401-1w` (`rak`), `lilygo-techo`
  (`techo`), `xiao-nrf54l15` (`xiao54`), `ablabs-xiao-nrf54l15-lr2021` (`xiao54lr`),
  `xiao-esp32s3` (`xiaos3`), `rak3112`, `rak4631` (no alias: `rak` is the RAK3401; WisBlock core, nRF52840, all five roles with feature
  `env-sensors`; released, tested on hardware as a repeater), `heltec-t096`
  (`t096`; nRF52840 with a KCT8103L PA, all five roles, the T1's features; released), `lilygo-tdeck`
  (`tdeck`; companion only, with the on-device UI, features `tdeck-ui`, `lua-apps` and `handheld-hotspot` (the
  on-demand WiFi and the update controller with its web upload, and the live WPA2 hotspot that a
  local `start ota` or the device opens; a mesh contact never reaches `start ota`)),
  `heltec-v3` (`hv3`), `heltec-v4` (`hv4`; one image for the V4.2 with a GC1109 FEM and the V4.3 with a
  KCT8103L) and `heltec-v4r8` (`hv4r8`): the Heltec WiFi LoRa 32 boards, ESP32-S3 with an SX1262,
  `untested`, six images each (`companion`, `repeater`, `room-server`, `sensor`, `kiss`,
  `observer`), headless (the display stays off), with no light sleep, uplink or bridge images and no
  GPS. The V3 (8 MB flash, no PSRAM) and the V4 (2 MB quad PSRAM) have no companion WiFi; the R8
  (8 MB octal PSRAM) has it. `seeed-t1000e` (`t1000e`): the Seeed T1000-E (nRF52840 with an LR1110
  radio and an AG3335 GPS, no screen; feature `lr1110`; roles `companion` (display-less),
  `repeater`, `maint` and `wipe`, plus the `bringup_t1000e` dev image, the first image to flash on
  new hardware), released, tested on hardware as a companion. `lilygo-tbeam-1w` (`tbeam1w`): ESP32-S3 (16 MB flash, 8 MB octal
  PSRAM) with an SX1262 behind a 1 W PA and a PA fan; the RAK3112's image set (companion with BLE
  and the companion's WiFi, light sleep on the repeater, room server and sensor), headless, no
  GPS, released, tested on hardware as a companion. `seeed-sensecap-solar` (`solar-p1`): the Seeed SenseCAP Solar Node P1 (a XIAO
  nRF52840 core with an SX1262, an L76KB GPS and the XIAO's 2 MB QSPI flash; features `qspi` and
  `gps`; the RAK4631's role set; the OTAFIX Solar bootloader reports `nRF52840-SeeedSenseCAPSolarP1-v1`; some units ship with the XIAO bootloader, which the tools accept with a warning), `untested`.
  `station-g2` (`g2`): the B&Q Station G2 (ESP32-S3, 16 MB flash, 8 MB octal PSRAM, an SX1262
  behind a PA; the RAK3112's image set without the RS-232 bridge, light sleep on the repeater, room
  server and sensor; headless, no GPS, no battery reading), `untested`. `lilygo-tbeam-supreme`
  (`tbeams3`): the LilyGo T-Beam Supreme with the SX1262, not the LR1121 (ESP32-S3FN8, 8 MB flash,
  an AXP2101 power chip, set up at boot: the radio and sensor rails and DC3 (the M.2 slot, 3.3 V,
  as MeshCore and Meshtastic) on; the GPS, SD card, header and other expansion rails off;
  `companion` (no WiFi), `repeater`, `room-server`, `sensor`, `kiss` and
  `observer`; the Heltec V3's partition table; light sleep on the repeater, room server and sensor),
  `untested`.
  `heltec-t114` (`t114`): the Heltec Mesh Node T114 (nRF52840 with an SX1262 and a GPS header;
  feature `gps`; the RAK4631's role set; headless: its TFT stays off), `untested`.
  `seeed-wio-tracker-l1` (`wio-l1`): the Seeed Wio Tracker L1 and L1 Pro (nRF52840 with an SX1262,
  an L76KB GPS and 2 MB QSPI flash; features `qspi`, `gps` and `env-sensors`; the RAK4631's role
  set; headless; bootloader id `TRACKER L1`), `untested`. The L1 1W is a different product, not
  supported: its stock bootloader reports the same id, so never flash it. `rak-wismesh-tag` (`wismesh-tag`):
  the RAK WisMesh Tag (nRF52840 with an SX1262 and an AT6558R GPS; feature `gps`; the RAK4631's role
  set; the OTAFIX bootloader's id is `WisMesh-Tag`, its drive label `RAK4631`; a factory Tag
  reports the RAK4631's id, which the tools accept with a warning for both boards: never flash a Tag as `rak4631`), `untested`.
  `elecrow-thinknode-m3` (`m3`): the Elecrow ThinkNode M3 (nRF52840 with an LR1110 radio and a GPS,
  no screen; features `lr1110` and `gps`; the RAK4631's role set; the OTAFIX bootloader's id is
  `nRF52840-ThinkNode-M3-v1`, accepted for it only; the stock Elecrow bootloader's id is not known,
  so the tools need `--allow-unknown-bootloader` for it), `untested`. GNSS reset P0.25 must stay
  unconfigured. `elecrow-thinknode-m1` (`m1`): the Elecrow ThinkNode M1 (nRF52840 with an SX1262, the
  T-Echo's 200x200 e-paper, a buzzer on P0.06, a GPS that works on hardware V1.0 only, and 2 MB QSPI
  flash; the T-Echo's features and role set; the OTAFIX bootloader's id is
  `nRF52840-ThinkNodeM1-v1`, accepted for it only; the stock drive label `ELECROWBOOT` is the M3's
  too, and its id is not known, so `--allow-unknown-bootloader`), `untested`. P1.01 and P1.08 must
  never be driven. `lilygo-techo-lite` (`techo-lite`): the LilyGo T-Echo Lite, not a T-Echo
  (nRF52840 with an SX1262 behind a two-GPIO RF switch, a 192x176 e-paper, an optional GPS module,
  one button; features `epd-192x176` and `gps`; the T-Echo's role set; its QSPI flash is not used;
  bootloader id `T-Echo-Lite-nRF52840`, refused for `techo`, as a T-Echo's id is for it), `untested`.
  There is no OTAFIX build for the Lite: never install the T-Echo's on it. Leave P0.18 (reset) alone.
  Every board has a release status (`Board::status` in `xtask/src/table.rs`, shown by
  `cargo xtask list --json`): `released`, `untested` or `unreleased`. The RAK3112 (the
  module on the RAK3312 core), the three Heltec WiFi LoRa 32 boards, the SenseCAP Solar Node P1, the Heltec T114, the Wio Tracker L1, the WisMesh Tag, the ThinkNode M3 and M1, the T-Echo Lite, the B&Q Station G2 and the LilyGo T-Beam Supreme are `untested`: they are released and the web flasher offers them (not yet the Heltec V3, V4 and V4-R8, the Station G2 or the T-Beam Supreme: it lacks their ESP32-S3 board checks, so use `cargo xtask` for those until then; the same goes for the T-Beam 1W, which is `released`),
  but the release notes and the flasher mark them "Untested" (not tested on hardware, or not soaked
  yet; expect bugs), to attract testers. The AB Labs XIAO LR2021 carrier (`xiao54lr`: a XIAO nRF54L15
  with an LR2021 radio, feature `lr2021`; roles `companion` and `repeater`, plus the
  `bringup_nrf54_lr2021` dev image) is `unreleased`: its images are built, never released, until soaked.
  A new board gets a status in `Board::status` and in `em_web::BOARD_STATUS` (a test keeps the two
  equal), and a page in `em-web/src/board_page.rs`; an ESP32-S3 board also gets its USB and PSRAM entry in
  `board_usb` (`em-web/src/lib.rs`). That is all the web flasher needs. The LR2021 carrier's Semtech PRAM patch (`em-radio/src/lr2021/pram.rs`) is under the Clear BSD licence, which grants no patent licence; that is accepted as a known limitation. Roles: `companion`, `repeater`, `room-server`, `sensor`,
  `kiss`, the uplink images `repeater-uplink` and `room-server-uplink` (ESP32-S3 boards only,
  feature `wifi`, about 1.1 MB; the same node role as `repeater` and `room-server`, so an OTA moves
  a node between them; released on the XIAO ESP32-S3 (`UPLINK_RELEASED` in
  `xtask/src/table.rs`), the RAK3112 ones too, marked untested), and `observer` (ESP32-S3 boards only, feature `wifi`; released on the XIAO ESP32-S3 (`OBSERVER_RELEASED`
  in `xtask/src/table.rs`), the RAK3112 one too, marked untested; about 1.0 MB), and the bridge repeaters
  `repeater-bridge-rs232` (XIAO nRF52840, RAK3401, XIAO ESP32-S3, RAK3112; feature `rs232-bridge`)
  and `repeater-bridge-espnow` (ESP32-S3 boards; feature `espnow-bridge`), the same node role as
  `repeater`. They are enabled in the image table (`BRIDGE_RELEASED` in `xtask/src/table.rs`) but
  not yet collected into releases; build them yourself. `bringup` and
  `p256-selftest` are debug-only and never shipped. The RAK3112 has a `companion` too (BLE and the
  companion's WiFi, the XIAO's image on the other board; released, marked untested). The XIAO ESP32-S3, RAK3112, T-Beam 1W, T-Beam Supreme and Station G2 `repeater`,
  `room-server` and `sensor` images have automatic light sleep (feature `light-sleep`, gated by
  `powersaving`, on by default for a new repeater or room server; `docs/differences.md`). Any new ESP32-S3 image that can sleep gets the feature (not the companion, KISS, observer, uplink or bridge images, which a radio or a cable link holds awake). `maint` and `wipe` are nRF52840 tool images (never
  nodes, published only in the tools bundle); `wipe` erases identity, contacts and bonds on boot, so
  never flash it to a node that was not backed up (`xtask flash` refuses it).
- Every repeater, room-server and sensor image (uplink and bridge images too) has the low-battery mode
  (feature `low-battery`, on by default in `fw-nrf` and `fw-esp`). xtask adds it by role and board, not
  through the table's rows. A board that cannot read its battery (XIAO ESP32-S3, RAK3112, Station G2)
  gets `eco` instead: name such a board in `Board::reads_battery` (`xtask/src/table.rs`). Companion,
  KISS, observer and tool images have neither.
- Output goes to `fw-nrf/out/` (ESP32-S3: `fw-esp/out/`). Details: `docs/building.md`,
  `docs/flashing.md`.
- On the ESP32-S3 boards, `--serial` is required and is the board's MAC (`AA:BB:CC:DD:EE:FF`).
- ESP32-S3 toolchain (the `wifi` images also compile MbedTLS from C: they need `cmake` and `make`
  on the host, with the Xtensa GCC and the `libclang` that espup provides): `cargo install espup --locked`, then
  `espup install --targets esp32s3 --toolchain-version 1.97.0.0`; `cargo install espflash --locked`
  (4 or newer); `pipx install esptool` (5 or newer). `cargo xtask` reads `~/export-esp.sh` itself:
  the file must be a regular file you own that group and others cannot write (`chmod go-w
  ~/export-esp.sh`). xtask removes the Espressif environment before it builds `fw-nrf`, so sourcing
  the file does no harm to nRF builds.
- `cargo xtask` also runs on Windows (`x86_64-pc-windows-msvc`; needs the MSVC build tools, LLVM and
  Python 3, see `docs/building.md`). Tested on Windows with a Heltec T1 only; the other boards, and `restore` and `recover`, are not. Everything
  that differs between the systems is in `xtask/src/platform/`: keep `cfg(windows)` and `cfg(unix)`
  out of the other modules (tests excepted). When you change it, also run
  `cargo clippy --locked --no-deps -p xtask --all-targets --target x86_64-pc-windows-gnu -- -D warnings`
  (`rustup target add x86_64-pc-windows-gnu`); CI runs the tests on Windows. `ota-keygen` and signing
  with `--key-file` work on Linux only.
- On nRF52840, `--serial` is required. Never guess the board: several boards share one flash base,
  so an image for the wrong board passes every check. Ask which board and serial. The stock RAK
  bootloader reports the same identity on a RAK3401 and a RAK4631, so the explicit board name
  (`rak` or `rak4631`) and `--serial` are the only guard between them. The same holds for the
  XIAO nRF52840 and the SenseCAP Solar Node P1 (`solar-p1`) when a Solar unit ships with the XIAO
  bootloader (the OTAFIX Solar build reports its own id, `nRF52840-SeeedSenseCAPSolarP1-v1`, and
  is refused for every other board): a Solar image drives P0.02 (GNSS wakeup) high, which is the
  XIAO's user button to GND; `flash` and `backup` warn for both boards when the drive shows the
  XIAO identity. The tools refuse a T1
  bootloader id for `t096` and a T096 id for `t1`, but accept a plain "Heltec" id for both, so
  give `t1` or `t096` explicitly too.
- On nRF54L15, `--serial` is an optional probe selector (`VID:PID:SERIAL`), except on `xiao54lr`:
  there it is required, and the xiao54 default probe is refused (see "Flash safety" below).
- Host crates build on stable. Firmware builds on the pinned nightly. Do not change the pin
  without building all images.

## Gates before every commit

Run these from the repo root. They are the CI commands. All must pass.

```sh
cargo fmt --all --check
cargo clippy --locked --workspace --all-targets --all-features -- -D warnings
cargo clippy --locked -p em-radio --all-targets -- -D warnings
cargo test --locked --workspace
cargo test --locked --manifest-path fw-nrf/host-tests/Cargo.toml --target x86_64-unknown-linux-gnu
cargo test --locked --manifest-path fw-nrf/host-tests/Cargo.toml --target x86_64-unknown-linux-gnu --features epd
cargo test --locked --manifest-path fw-nrf/host-tests/Cargo.toml --target x86_64-unknown-linux-gnu --features epd-192x176
cargo test --locked --manifest-path fw-nrf/tools/p256-vectors/Cargo.toml --target x86_64-unknown-linux-gnu
cargo test --locked --manifest-path fw-esp/host-tests/Cargo.toml
cargo test --locked -p embermesh --features handheld-pin,handheld-cli
cargo test --locked -p embermesh --features eco
cargo test --locked -p em-app --features ble,ble-ota,lfs-cache,apps
python3 -I fw-nrf/tools/tests/test_tools.py
python3 -I fw-esp/tools/hil/tdeck-ota/test_shot.py
cargo build --locked -p em-flashrules --target wasm32-unknown-unknown
cargo xtask build all 2>&1 | tee /tmp/xtask.log; ! grep WARN /tmp/xtask.log
```

The `em-conformance` test `dead_pair_oracle` needs a ZephCore 1.19.2 tree when one is present
(`ZEPHCORE_UPSTREAM`, else `../zephcore`); it fails on an older one.

CI builds the ESP32-S3 images with a fixed CI-only stand-in OTA public key (`CI_SIZE_GATE_OTA_PUBKEY`
in `.github/workflows/build.yml`; nobody holds its private half), because the release builds them
with the release key, which makes them 0.05 to 0.75 KiB larger than the keyless images of the
plain command above. To reproduce the CI sizes locally, run
`EM_OTA_PUBKEY=c48354bcc834b69c9ed0748cadb776d869687660b9cd0950dd0924c19e9610e0 cargo xtask build all`. Those images are for size
measurement only: never publish or flash one to a node in use.

When you touch `fw-nrf/`, also run clippy there, once per chip (CI: `.github/workflows/firmware.yml`):

```sh
cd fw-nrf
cargo clippy --locked --lib --bins -- -D warnings
cargo clippy --locked --lib --bins --features p256-selftest -- -D warnings
cargo clippy --locked --lib --bins --features rs232-bridge -- -D warnings
cargo clippy --locked --lib --bins --features ext-probe -- -D warnings
cargo clippy --locked --lib --bins --features env-sensors -- -D warnings
cargo clippy --locked --lib --bins --features gps,env-sensors -- -D warnings
cargo clippy --locked --lib --bins --features nrf52840,lr1110,gps -- -D warnings
cargo clippy --locked --lib --bins --features epd-192x176,gps -- -D warnings
cargo clippy --locked --lib --bins --no-default-features --features nrf52840,stack-logs,qspi -- -D warnings
cargo clippy --locked --lib --bins --target thumbv8m.main-none-eabihf --no-default-features \
  --features nrf54l15,low-battery -- -D warnings
cargo clippy --locked --lib --bins --target thumbv8m.main-none-eabihf --no-default-features \
  --features nrf54l15,uart-companion,debug-awake -- -D warnings
cargo clippy --locked --lib --bins --target thumbv8m.main-none-eabihf --no-default-features \
  --features nrf54l15,p256-selftest -- -D warnings
cargo clippy --locked --lib --bins --target thumbv8m.main-none-eabihf --no-default-features \
  --features nrf54l15,ext-probe -- -D warnings
cargo clippy --locked --lib --bins --target thumbv8m.main-none-eabihf --no-default-features \
  --features nrf54l15,lr2021,uart-companion,debug-awake -- -D warnings
cargo clippy --locked --lib --bins --target thumbv8m.main-none-eabihf --no-default-features \
  --features nrf54l15,uart-companion,debug-awake,rtt,hang-test -- -D warnings
```

When you touch `fw-esp/`, also run these inside `fw-esp/` (CI: `.github/workflows/firmware.yml`).
They need the Espressif toolchain (see above; source `~/export-esp.sh` for plain `cargo`):

```sh
cd fw-esp
cargo fmt --check
cargo clippy --locked --release --bins -- -D warnings
cargo clippy --locked --release --bins --features wifi -- -D warnings
cargo clippy --locked --release --bins --features ota-ap -- -D warnings
cargo clippy --locked --release --bins --features wifi,ota-ap -- -D warnings
cargo clippy --locked --release --bins --features ota-ap,rs232-bridge -- -D warnings
cargo clippy --locked --release --bins --features espnow-bridge -- -D warnings
cargo clippy --locked --release --bins --features ota-ap,light-sleep -- -D warnings
cargo clippy --locked --release --bins --no-default-features --features esp32s3,stack-logs,ota-ap,light-sleep,eco -- -D warnings
cargo clippy --locked --release --bins --no-default-features --features esp32s3,stack-logs,ota-ap,companion-wifi -- -D warnings
cargo clippy --locked --release --bins --features ota-ap,light-sleep,ext-probe -- -D warnings
cargo clippy --locked --release --bins --features pa-fan,ota-ap,light-sleep -- -D warnings
cargo clippy --locked --release --bins --features pa-fan,ota-ap,companion-wifi -- -D warnings
cargo clippy --locked --release --bins --features pa-fan,wifi -- -D warnings
cargo clippy --locked --release --bins --features pa-fan,ota-ap,rs232-bridge -- -D warnings
cargo clippy --locked --release --bins --features pa-fan,espnow-bridge -- -D warnings
cargo clippy --locked --release --bins --features external-pa,ota-ap,light-sleep -- -D warnings
cargo clippy --locked --release --bins --no-default-features --features esp32s3,stack-logs,external-pa,ota-ap,light-sleep,eco -- -D warnings
cargo clippy --locked --release --bins --features external-pa,ota-ap,companion-wifi -- -D warnings
cargo clippy --locked --release --bins --features external-pa,wifi -- -D warnings
cargo clippy --locked --release --bins --features external-pa,espnow-bridge -- -D warnings
cargo clippy --locked --release --bins --features axp2101,ota-ap,light-sleep -- -D warnings
cargo clippy --locked --release --bins --features axp2101,ota-ap -- -D warnings
cargo clippy --locked --release --bins --no-default-features --features esp32s3,stack-logs,axp2101,ota-ap -- -D warnings
cargo clippy --locked --release --bins --features axp2101,wifi -- -D warnings
cargo clippy --locked --release --bin lilygo_tdeck_companion --features tdeck-ui -- -D warnings
cargo clippy --locked --release --bin lilygo_tdeck_companion --features handheld-ota -- -D warnings
cargo clippy --locked --release --bin lilygo_tdeck_companion --features handheld-hotspot -- -D warnings
cargo clippy --locked --release --bin lilygo_tdeck_companion --features ota-bench -- -D warnings
cargo clippy --locked --release --bin lilygo_tdeck_companion --features handheld-hotspot,lua-apps -- -D warnings
cargo clippy --locked --release --bin lilygo_tdeck_companion --features handheld-hotspot,lua-bench -- -D warnings
cargo clippy --locked --release --manifest-path ../em-lua/Cargo.toml --target xtensa-esp32s3-none-elf -- -D warnings
cargo clippy --locked --release --manifest-path ../em-appkit/Cargo.toml --target xtensa-esp32s3-none-elf -- -D warnings
cargo clippy --locked --release --bin lilygo_tdeck_ui_stress --features ui-stress -- -D warnings
cargo build --locked --release --bin bringup_esp --bin chiptest_esp   # `xtask build all` builds the rest
```

`xtask` exits 0 on a size warning. CI fails on any `WARN` line, so you must check for it.

## Commits

- Conventional Commits: `type(scope)!: subject`. Imperative subject, no trailing period.
- Types: `feat`, `fix`, `docs`, `style`, `refactor`, `perf`, `test`, `build`, `ci`, `chore`, `revert`.
- Example scopes: `xtask`, `fw-nrf`, `em-radio`, `em-app`, `em-host`, `em-conformance`, `cli`,
  `prefs`, `ble`, `vendor`, `docs`, `release`.
- A breaking change has `!` after the scope and a `BREAKING CHANGE:` footer that says what breaks and
  what to do. Release notes are generated from commit messages: breaking commits come first, with
  that footer's text.
- Commits are signed. Do not use `--no-gpg-sign` or `-c commit.gpgsign=false`.
- Do not commit unless asked. Do not push, tag or force-push.

## Branches and releases

- Work on `dev`. `main` holds releases.
- Test builds of any commit, for users to try, come from Actions, Test build
  (`docs/develop/contributing.md`, "Test builds"). They never count as releases.
- Pre-releases run from `dev`: Actions, Prerelease, Run workflow. It tags `v<version>-rc.<n>`; the
  Release workflow then builds and publishes a GitHub pre-release. Do not create release tags by hand.
- A final release (`v<version>`) comes from the same workflow, and only when a maintainer decides it:
  set `kind` to `final` and type the version again in `confirm_final` (the default is a
  pre-release). It is refused unless CI and Firmware passed on the commit, the tag is new,
  `docs/releases/v<version>.md`, its hand-written summary, exists and `.github/ember-meshcore-ref` on
  `dev` names a full commit (a pull request sets it first). It is published as the latest
  release, not as a pre-release. An agent never starts one.
- After a final is published, a maintainer brings `main` to the release commit: a fast-forward to the
  commit of `dev` below the tag, or a pull request from `dev` to `main`
  (`docs/develop/contributing.md`, "Make a final release"). GitHub takes the README, the issue forms
  and the scheduled workflows from `main`.
- The Prerelease workflow writes the full ember-meshcore commit into the tag's
  `.github/ember-meshcore-ref`. Every job of a release builds with that commit, and `manifest.json`
  (`emberMeshcoreCommit`) and the notes name it. The jobs of a release use no caches.
- A release holds the firmware images, the nRF54 tools, `SHA256SUMS`, the signed manifest and the
  tools bundle `embermesh-tools-<tag>.tar.gz`: the nRF52840 `maint` and `wipe` tools, `em-web`, and
  the bootloader updaters pinned in `.github/otafix.lock` and `.github/gdfu.lock` (with
  `.github/gdfu-LICENSE.txt`). `LICENSE`, `THIRD_PARTY_NOTICES.txt` and Lua's licence
  (`vendor/lua/LICENSE`, as `LICENSE-lua.txt`; Lua is in the T-Deck image) are published on their own
  and in the bundle.
- `THIRD_PARTY_NOTICES.txt` holds the licences of all software in a release that is not ours. After
  a change to a `Cargo.lock` or to `vendor/`, make it again with
  `python3 -I .github/scripts/third_party_notices.py` and commit it; CI (Advisories) refuses an old
  one. Ported code, C code, fonts and binary libraries are listed by hand in that script (`EXTRAS`):
  add yours there, with its licence text.
- A wrong bootloader pin can leave a board that only an SWD probe
  recovers: change a lock only from the released files, and have it reviewed.
- Firmware version: `<upstream MeshCore version>.<EmberMesh revision>`, for example `1.19.0.1`,
  defined once in `embermesh/src/version.rs`. Bump it there only. The tag must match it. The images
  of a pre-release add its number (`1.19.0.1-rc.8`): the Release workflow gives the tag to the
  builds as `EM_RELEASE_TAG`, and checks every image for it
  (`.github/scripts/check-image-versions.py`).
- The Release workflow builds the XIAO ESP32-S3 images with the repository variable
  `EM_OTA_PUBKEY`, signs the `.ota` packages in the protected `release` environment, and checks that
  every published ESP32-S3 file carries that key (`.github/scripts/verify-esp-key.py`). The release
  stops if the variable is empty. Keep an offline backup of the signing key: without it, deployed
  nodes cannot be updated over the air to a build with another key. Details: `docs/ota.md`.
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
- Size gates (warn targets per image, fail limits, free RAM, main stack) live in `xtask/src/table.rs`. Change a
  target there and say why in the commit message. Do not raise a target to silence a warning.
- `fw-nrf/tools/size_report.py <elf>` lists the largest contributors.

## Vendored crates

- Each local change to a crate in `vendor/` is listed in that crate's `PATCHES.md` and in
  `vendor/VENDOR.md`, in the same commit.
- Keep patches small. Report a patch upstream when it fixes a bug there.
- When you change a `Cargo.lock`, a crate in `vendor/` or a dependency, run
  `python3 -I .github/scripts/cargo_deny.py` (needs `cargo install cargo-deny --locked`; CI:
  `.github/workflows/advisories.yml`). It checks every lockfile and the vendored crates for security
  advisories, licences and sources, and refuses a path crate that is neither ours nor in `vendor/`.
  An accepted advisory goes into `deny.toml` (into
  `fw-esp/deny.toml` for `fw-esp`), with the reason. Read the terms of a licence before you allow it.

## Hardware safety

A mistake here can brick a board or flash someone else's.

- Address boards only by `/dev/serial/by-id/*<SERIAL>*`. Never use `/dev/ttyACMn`. Ports renumber,
  and the wrong board has been flashed this way.
- Only one process may read a serial port at a time. Stop any monitor before you flash or test.
- Never write the nRF UICR. It can lock a chip permanently.
- On nRF54L15, use only `cargo xtask {backup,flash,restore,recover} xiao54|xiao54lr` or, for
  xiao54 only, the scripts `fw-nrf/tools/nrf54-*.sh`. Back up with `cargo xtask backup xiao54 <dir>` (`nrf54-backup.sh`) before any
  erase. `cargo xtask recover xiao54 <dir>` (`nrf54-recover.sh`) is the only tool that erases the whole chip;
  `restore` puts the backup's `full.bin` back without an erase. `nrf54-backup.sh`
  writes the xiao54 `board.txt`; only older backups lack it and count as legacy xiao54 backups. xtask
  and the scripts refuse a `board.txt` for any other board, and xtask refuses a backup without one
  for `xiao54lr`. The scripts are xiao54 only: drive the LR2021 carrier through xtask.
- The nRF54 tools default to the maintainers' probe (the SX1262 XIAO). That is the default,
  overridable with `NRF54_PROBE`. Set `NRF54_PROBE` to your own probe; do not edit the scripts or
  the xtask code.
- Flash safety, `xiao54lr`: `flash`, `backup`, `restore` and `recover` require `--serial`. There is
  no default probe, `NRF54_PROBE` is not used, and the xiao54 default probe is refused. An SX1262
  image on the LR2021 carrier drives pins against the other radio's outputs. xtask prints the board
  and probe before it writes. The nRF54 `board.txt` records no device id, so a backup can be
  restored onto a different carrier (an identity clone); restore only onto the node the backup came
  from.
- Do not erase the whole chip on nRF52840. The firmware keeps identity, prefs and bonds outside the app area.
- On the ESP32-S3 boards, use only `cargo xtask {backup,flash,restore,recover} <board> --serial <MAC>`.
  Address a board by its MAC, which is in `/dev/serial/by-id/usb-Espressif_USB_JTAG_serial_debug_unit_<MAC>-if00`.
  Never use `/dev/ttyACMn`. The exception is the Heltec V3: its USB port is a CP2102 bridge whose
  by-id name carries no MAC, so give `--serial <MAC>` and `--port /dev/serial/by-id/usb-Silicon_Labs_CP210*`
  (the full by-id path), never `/dev/ttyUSBn`. `--port` is refused for every other board. Several
  CP2102s report the same USB serial: with two V3s plugged in, unplug one. Never flash a V4 image to a
  V4-R8 or the reverse: the R8's GPIO33 to GPIO37 are its octal PSRAM, where the V4 has its LED, its Vext
  switch and its battery switch. xtask refuses by the image name and by the chip's PSRAM eFuse; do not
  work around either. Never run `espflash erase-flash` (or any erase) by hand: xtask erases
  only in `recover` (the whole flash, from a verified backup) and in `flash --erase-data` (the bond
  store and `/lfs`).
- Flashing an ESP32-S3 node that runs another image (ZephCore, Arduino MeshCore, an RNode, a blank
  chip) needs `--backup <dir>`: a current `cargo xtask backup` of that very node. `--erase-data`
  also needs `--backup`; ask the user before you use it, because it gives the node a new identity.
  Do not work around these checks. Restore with `--clone-identity` only when the user asks for it.
- Flash firmware that is not EmberMesh (a MeshCore or ZephCore release file) only with
  `cargo xtask flash <board> --foreign <file> --image-for <board> --serial <SERIAL> --backup <dir>`,
  on every chip. The backup must be current, taken from that node right before. Ask the user
  before you use `--replace-bootloader` (an ESP32-S3 merged image replaces the bootloader and
  partition table). Never work around a refusal code (`E_*`): get the right file, or stop and
  report. Do not copy a foreign UF2 to a drive, or write one with `espflash`, `probe-rs` or
  `nrfutil`, by hand. The rules are in the `em-flashrules` crate; see `docs/flashing.md`.
- Serial DFU is allowed when an nRF52840 board will not enter its UF2 drive for flashing,
  especially after non-EmberMesh firmware: stock MeshCore and other Adafruit-core apps answer the
  1200-baud touch with the bootloader's serial-only DFU mode (USB `239a:002a`, or a CDC port with no
  drive), and a double-tap reset does not always take. Then flash EmberMesh's own DFU package for
  that board (`fw-nrf/out/<board>_<role>-ota.zip`, built by `cargo xtask build`) with
  `adafruit-nrfutil dfu serial --package <zip> -p /dev/serial/by-id/<the bootloader's port> -b 115200`
  (PlatformIO ships it as `tool-adafruit-nrfutil`). Take a `cargo xtask backup` first whenever the
  board can still be backed up, check the by-id serial is that board's, and once EmberMesh runs,
  use `cargo xtask restore --data-only` if its data needs putting back. Only EmberMesh packages
  go this way; foreign images still go through `flash --foreign`.
- Bench features `dev-stats`, `fault-test`, `dmg-test`, `sd-bench`, `settings-probe`, `ota-bench`, `lua-bench` and
  `ext-probe` of `fw-esp` never go into an image you flash to a node the user uses (`sd-bench` logs every T-Deck backup
  passphrase; it compiles only together with `ui-stress`; `settings-probe` changes the node's
  settings on a script, and only `cargo xtask build lilygo-tdeck companion --settings-probe` builds
  it, as a `-settings-probe` image, never in `build all` or a signed image; `ota-bench` is the T-Deck
  update bench: its USB console injects keys into the UI, saves WiFi settings, prints the web
  upload window's code and sends a picture of what the UI draws (`ui shot`: the UI's drawing, not
  the panel; it shows whatever the allowed pages show: messages, contact names and positions, and anything
  typed or received, a password somebody wrote in a chat included, so a picture stays out of shared
  logs, issues and commits; the device refuses the backup passphrase, the update page, the QR code and the
  Bluetooth PIN; see `fw-esp/src/tdeck/ota_shot.rs`), and only `cargo xtask build lilygo-tdeck
  companion --ota-bench` builds it, as an `-ota-bench` image, never in `build all`, a release or a signed image; its hardware test is
  `fw-esp/tools/hil/tdeck-ota/tdeck-ota.sh`, which follows the WiFi env-file rules of "Observer
  hardware tests" and uses throwaway OTA keys only; `lua-bench` is the Lua bench:
  its USB console opens built-in test apps, hostile ones among them, and only `cargo xtask build
  lilygo-tdeck companion --lua-bench` builds it, as a `-lua-bench` image, never in `build all`, a
  release or a signed image. The companion itself has `lua-apps`: an app's permissions come from the
  user, never from the app's files, and nothing an app prints goes into its log). The same goes for `ext-probe`, a repeater with
  a test extension that crashes the node on command (`docs/extensions.md`): only `cargo xtask build
  <xiao|xiao54|xiaos3> repeater --ext-probe` builds it, as an `-ext-probe` image, never in `build all`,
  a release or a signed image. Its `probe send` transmits, so the rules of Radio testing apply. The same
  goes for `dmg-test` on nRF52840: only
  `cargo xtask build <board> companion --dmg-test` builds it (a `-dmg-test` image, never in
  `build all`), for the bench. The same goes for `rx-fix-8b5` (the SX1262's
  earlier strong-signal receive fix, for a comparison): only
  `cargo xtask build <board> <companion|repeater> --rx-fix-8b5` builds it (nRF52840 boards with an
  SX1262; a `-rx-fix-8b5` image, flashed with `--image`, never in `build all`, a release or a signed
  image). The experimental `crypto-v2` companion is kept out the same way:
  only `cargo xtask build <board> companion --crypto-v2` builds it (a `-cryptov2` image, nRF52840
  companions, never in `build all`, a release or a signed image). The `radio_test_esp` bin needs `--features radio-test` and `EM_TEST_RADIO`, which
  the user gives (see Radio testing).
- RAK3112, Heltec V3, V4 and V4-R8, SenseCAP Solar Node P1, Heltec T114, Wio Tracker L1, WisMesh Tag, ThinkNode M3 and M1, LilyGo T-Echo Lite, B&Q Station G2 and LilyGo T-Beam Supreme images are released, marked Untested (`Board::status`). Only
  the AB Labs LR2021 carrier is unreleased: do not publish its images. The T-Deck bench image `lilygo_tdeck_ui_stress` (`cargo xtask build lilygo-tdeck bringup`,
  feature `ui-stress`) never goes on a node the user uses. The T1000-E's `bringup_t1000e` image is
  dev only and never shipped. The T1000-E bootloader may not read its button (it expects the
  opposite polarity): enter it with a 1200-baud touch (first choice) or `start dfu`; holding the
  button while plugging in rarely works. A T1000-E (or any nRF52840 board) coming from Meshtastic
  or another non-ZephCore firmware needs its wipe image once before the first node image, or its
  `/lfs` stays unmountable (the boot console warns).
- `start dfu` and the fault console's `dfu` leave an ESP32-S3 in its ROM loader. Press EN/RESET or
  power-cycle the board, or run an xtask flash or reset, which clears it. `poweroff` on the RAK3112
  (no button) also needs EN/RESET or a power cycle to wake.
- `EMBERMESH_ALLOW_NO_GIT=1` lets `backup`, `restore` and `recover` write where `git` is missing.
  Set it only when git is really not installed. The old name `NRF54_ALLOW_NO_GIT` still works as an
  alias when the new one is unset.
- Never print keys, PINs or message contents in logs, test output or commit messages. Backup files
  hold private keys: keep them out of git.

## OTA keys and signing

Docs: `docs/ota.md`. The ESP32-S3 images take signed `.ota` updates; the key decides who can
reflash every node in the field.

- Never commit, print or log an OTA signing key or its seed: not in code, scripts, docs, test
  output, commit messages or PRs. `cargo xtask ota-keygen <dir>` writes it (mode 600) to a directory
  outside any git work tree; the tools refuse a path inside one.
- Do not read a key file into the conversation. Pass it to `cargo xtask sign` by path
  (`--key-file`) or on standard input (`--key-stdin`).
- The OTA key is not a node identity. Never import it as a node's key (`set prv.key`), and never set
  `EM_OTA_PUBKEY` to a node's public key. A node whose identity is the OTA key refuses OTA.
- For hardware tests use a separate throwaway key (`ota-keygen` into a temp directory outside the
  repo), built into the test image with `EM_OTA_PUBKEY=<its public key>`. Never test with the
  release key, and never put the release key on a bench.
- `cargo xtask sign` refuses dev images (no key built in), bench images (`fault-test`,
  `dev-stats`, `dmg-test`, `settings-probe`, `ota-bench`, `lua-bench`, `ext-probe`) and images built for another key. Do not work around this. A dev image accepts
  unsigned updates from anyone in range: never flash one to a node the user uses.
- Release signing happens only in the Release workflow, in the protected `release` environment (the
  variable `EM_OTA_PUBKEY`, the secret `EM_OTA_SIGNING_KEY`). Do not move the secret elsewhere, add
  steps that can see it, or sign images built outside that job.

## Radio testing

- Do not hard-code a channel in code, scripts or docs you write.
- Before any test transmission, ask the user for a test channel that is legal in their region and
  separate from their live mesh: frequency, bandwidth, SF and CR.
- After every radio change, reboot the node and check `get radio.active` shows `tx_enabled=1 (open)`.
- Respect each board's TX power cap. The RAK3401 1 W board is capped at 22 dBm. The Heltec T096
  (KCT8103L PA) is capped at 22 dBm too, about 28 dBm out, and starts at 9 dBm; test it at low
  power first. The Heltec V4 and V4-R8 (GC1109 or KCT8103L FEM) are capped at 22 dBm as well, about
  28 dBm out, and start at 10 dBm; test them at low power first. The V3 has no FEM: 22 dBm is the
  chip's own output. The LilyGo T-Beam 1W is capped at 22 dBm too, about 32 dBm out of its PA, and
  starts at 10 dBm; test it at low power first, with an antenna on.
- The B&Q Station G2 is capped at 19 (the SX1262 drive setting, about 35 dBm out of its PA; above
  that the PA can burn out) and starts at 7 (about 27 dBm out). Test it at 7 or lower, always with an
  antenna on. The LilyGo T-Beam Supreme has no PA: its cap of 22 dBm is the chip's own output.
- Never drive a node you were not told to use.

## Observer hardware tests

The observer (`docs/observer.md`) has its own scripts in `fw-esp/tools/hil/observer/`. They need a
WiFi network and a broker, and they handle secrets.

- Run the broker with `broker.sh gen <dir>` and `broker.sh dstart <dir>`: Mosquitto in Docker
  (image pinned by digest), plain MQTT on 1883 and TLS on 8883. The directory holds a test CA, a
  server key and a random MQTT password. Keep it outside any git work tree (`gen` refuses
  otherwise). Stop it with `dstop`.
- Drive the board with `hil.sh` (`creds`, `cmd`, `ca`, `watch`, `sub`, `leaks`), always by MAC.
  Run `hil.sh` and `broker.sh` under `bash --noprofile --norc`. Test TLS modes 0, 1 and 2 and a
  wrong CA (`wrong-ca.crt`, which the board must refuse).
- The WiFi SSID and PSK come from an env file outside the repo
  (`~/.config/embermesh/hil-wifi.env`: `EM_HIL_WIFI_SSID`, `EM_HIL_WIFI_PSK`; `EM_HIL_WIFI_ENV`
  names another path). Never put them on a command line, in a log, in a doc or in a commit.
- After every run, check each console log and broker capture with `hil.sh leaks <dir> <file>...`.
  It must report no secret. Fix a leak before anything else.
- The observer never transmits, so the radio-testing rules above (test channel, TX checks) do not
  apply to it. Do not hard-code a channel for it either. Set its radio from the user's values.
- A backup of an observer node holds the WiFi PSK and the MQTT password in plaintext: handle it
  like a private key.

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

Crypto, pairing, the RNG, and flash tooling (`xtask/src/flash.rs`, `xtask/src/backup/esp32s3/`
including the `espflash.rs` `--port` handling, `em-flashrules/`, `fw-nrf/tools/`) need a review
before merge. The ADC1 lend of the battery reading (`fw-esp/src/chip/battery.rs`, `adc1_oneshot`) borrows
the RNG's entropy source, so it needs a review too. Say so in the PR and do not self-merge.
