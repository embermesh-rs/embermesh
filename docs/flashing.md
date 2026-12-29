# Flashing

How to put an EmberMesh image on each supported board. You need the image files first: build them
with [building.md](building.md), or use a prebuilt set. To update a node that already runs
EmberMesh without a cable, see [ota.md](ota.md).

| Board | Chip | How you flash | Section |
|---|---|---|---|
| Seeed XIAO nRF52840 | nRF52840 | UF2 drive | [nRF52840 boards](#nrf52840-boards-uf2) |
| Heltec Mesh Node T1 | nRF52840 | UF2 drive | [nRF52840 boards](#nrf52840-boards-uf2) |
| RAK3401 + RAK13302 1 W | nRF52840 | UF2 drive (serial DFU if the factory app is still on) | [RAK3401](#rak3401-with-the-factory-app) |
| LilyGo T-Echo | nRF52840 | UF2 drive | [nRF52840 boards](#nrf52840-boards-uf2) |
| RAK4631 WisBlock core | nRF52840 | UF2 drive | [RAK4631](#rak4631) |
| Heltec Mesh Node T096 | nRF52840 | UF2 drive | [Heltec T096](#heltec-t096) |
| Seeed T1000-E | nRF52840 | UF2 drive (label `T1000-E`) | [Seeed T1000-E](#seeed-t1000-e) |
| Seeed SenseCAP Solar Node P1 | nRF52840 | UF2 drive (the OTAFIX Solar bootloader, or the XIAO's). Untested on hardware: released, marked Untested | [Solar Node P1 and T114](#seeed-sensecap-solar-node-p1-and-heltec-t114-untested) |
| Heltec Mesh Node T114 | nRF52840 | UF2 drive (label `HT-n5262`). Untested on hardware: released, marked Untested | [Solar Node P1 and T114](#seeed-sensecap-solar-node-p1-and-heltec-t114-untested) |
| Seeed Wio Tracker L1 (not the L1 1W) | nRF52840 | UF2 drive (label `TRACKER L1`). Untested on hardware: released, marked Untested | [Wio Tracker L1 and WisMesh Tag](#seeed-wio-tracker-l1-and-rak-wismesh-tag-untested) |
| RAK WisMesh Tag | nRF52840 | UF2 drive (label `RAK4631`, though it is not a RAK4631). Untested on hardware: released, marked Untested | [Wio Tracker L1 and WisMesh Tag](#seeed-wio-tracker-l1-and-rak-wismesh-tag-untested) |
| Elecrow ThinkNode M3 | nRF52840 | UF2 drive (label `ELECROWBOOT` stock, `ThinkNodeM3` OTAFIX). Untested on hardware: released, marked Untested | [ThinkNode M3](#elecrow-thinknode-m3-untested) |
| Elecrow ThinkNode M1 | nRF52840 | UF2 drive (label `ELECROWBOOT` stock, `ThinkNodeM1` OTAFIX). Untested on hardware: released, marked Untested | [ThinkNode M1](#elecrow-thinknode-m1-untested) |
| LilyGo T-Echo Lite | nRF52840 | UF2 drive (label `NRF52BOOT`). Not a T-Echo. Untested on hardware: released, marked Untested | [T-Echo Lite](#lilygo-t-echo-lite-untested) |
| Seeed XIAO nRF54L15 | nRF54L15 | SWD with the tools in `fw-nrf/tools/` | [nRF54L15](#xiao-nrf54l15-swd) |
| Seeed XIAO ESP32-S3 + Wio-SX1262 | ESP32-S3 | `cargo xtask flash` over USB (`espflash`) | [ESP32-S3](#esp32-s3-xiao-esp32-s3-and-rak3112) |
| RAK3112 (the ESP32-S3 module on the RAK3312 core) | ESP32-S3 | `cargo xtask flash` over USB. Released, marked Untested | [ESP32-S3](#esp32-s3-xiao-esp32-s3-and-rak3112) |
| LilyGo T-Deck | ESP32-S3 | `cargo xtask flash` over USB, or the signed `.ota` from the device's Firmware update app. Released | [ESP32-S3](#esp32-s3-xiao-esp32-s3-and-rak3112) |
| Heltec WiFi LoRa 32 V3 | ESP32-S3 | `cargo xtask flash` over USB with `--serial` and `--port` (its USB port is a CP2102 bridge). Released, marked Untested | [Heltec V3](#heltec-wifi-lora-32-v3-heltec-v3-cp2102-port) |
| Heltec WiFi LoRa 32 V4 (V4.2 and V4.3) | ESP32-S3 | `cargo xtask flash` over USB. Released, marked Untested | [Heltec V4 and V4-R8](#heltec-wifi-lora-32-v4-and-v4-r8) |
| Heltec WiFi LoRa 32 V4-R8 | ESP32-S3 | `cargo xtask flash` over USB. Released, marked Untested | [Heltec V4 and V4-R8](#heltec-wifi-lora-32-v4-and-v4-r8) |
| LilyGo T-Beam 1W | ESP32-S3 | `cargo xtask flash` over USB (the first time from another firmware: BOOT + RST into the ROM loader) | [T-Beam 1W](#lilygo-t-beam-1w) |
| B&Q Station G2 | ESP32-S3 | `cargo xtask flash` over USB. Released, marked Untested | [Station G2](#bq-station-g2) |
| LilyGo T-Beam Supreme (SX1262 version only) | ESP32-S3 | `cargo xtask flash` over USB. Released, marked Untested | [T-Beam Supreme](#lilygo-t-beam-supreme) |

## Web flasher

You can also install, back up, restore, erase and update the bootloader of a node from a web page,
with no tools to install. It runs in desktop Chrome or Edge, and nothing leaves your browser. The
page shows which boards and roles it offers, and marks the untested boards "Untested". If yours is
not there, use `cargo xtask`. The AB Labs LR2021 carrier is not listed. Its backup files are the
`.embackup` files that `cargo xtask backup-open` reads (see
[Encrypted backup files](#encrypted-backup-files-backup-seal-backup-open)).

The flasher's own docs are in the `flasher` repository: `README.md`, `docs/using.md` (how to use
it), `docs/security.md` and `docs/maintaining.md` (for maintainers).

## Before you start

- Pick the image that matches your board and the role you want. Roles: `companion` (phone app over
  BLE or USB), `repeater`, `room_server`, `sensor`, `kiss` (KISS modem on the USB serial port), and on the ESP32-S3 boards
  `observer` (hears the mesh and publishes to MQTT over WiFi; see [observer.md](observer.md)),
  `repeater-uplink` and `room-server-uplink` (the repeater and room server with the MQTT broker
  uplink; the plain `repeater` and `room_server` have none). The
  RAK3401 has only `companion` and `repeater`; the RAK4631, the Heltec T096, the SenseCAP Solar Node P1, the Heltec T114, the Wio Tracker L1, the WisMesh Tag, the ThinkNode M3 and M1 and the T-Echo Lite have the five node roles. The bridge repeaters `repeater-bridge-rs232` (XIAO
  nRF52840, RAK3401, both ESP32-S3 boards) and `repeater-bridge-espnow` (ESP32-S3 boards) join two
  repeaters over a wire or ESP-NOW. They are not in the releases yet: build them yourself
  ([bridges.md](bridges.md#get-a-bridge-image)). The three Heltec
  WiFi LoRa 32 boards have the six node roles (`companion`, `repeater`, `room_server`, `sensor`,
  `kiss`, `observer`) and no uplink or bridge images.
- Do not erase the whole chip. The firmware keeps its identity, settings, contacts and BLE bonds in
  flash outside the app area, and a UF2 flash of an EmberMesh image leaves them alone. Another
  firmware's UF2 may not: it can erase or reformat them, so use [`flash --foreign`](#flashing-other-firmware-foreign-images)
  with a backup. A whole-chip erase loses them. On the ESP32-S3 boards only `recover` erases the
  whole flash.
- Coming from MeshCore on a XIAO nRF52840? MeshCore's "format" UF2 does not reset an EmberMesh
  node's BLE bond store (the bonds live outside what that UF2 touches). Before you pair a phone
  that has forgotten the node, use the CLI `erase` (a factory reset: it formats `/lfs` and erases
  the bonds) and remove the node on the phone as well.
- Back up first. On nRF52840 boards see [backup, restore and recover](#nrf52840-backup-restore-and-recover);
  on the nRF54L15 see [Back up](#1-back-up); on the ESP32-S3 boards see
  [ESP32-S3 backup](#esp32-s3-backup-restore-and-recover).
- Coming from ZephCore? Read [migrating-from-zephcore.md](migrating-from-zephcore.md) first.
- A new node does not transmit until you set a radio preset. See
  [After flashing](#after-flashing).

## nRF52840 boards (UF2)

These boards have a UF2 bootloader. It shows a USB drive; copying a `.uf2` file to the drive
writes the app and reboots.

Each image is built for one bootloader layout: the XIAO, the T1000-E, the SenseCAP Solar Node P1
and the Wio Tracker L1 use base `0x27000`, the others `0x26000`. Only flash the image named for your board. Image names are in
[building.md](building.md#build-the-images).

### The quick way: `cargo xtask flash`

`cargo xtask flash` does steps 1 and 2 below for you (on Linux, and on Windows with the
differences in [Windows](#windows)):

```sh
cargo xtask build xiao repeater
ls /dev/serial/by-id/                      # the board's serial is in the name, after the last "_"
cargo xtask flash xiao repeater --serial <SERIAL>
```

`--serial` is required, and the command never picks a board for you: the board type cannot be read
from USB, and several boards share one flash base, so an image for the wrong board would pass every
check. The stock RAK bootloader reports the same identity on a RAK3401 and a RAK4631, so for those
two the board name and `--serial` are the only guard: `rak` is the RAK3401, and the RAK4631 is
`rak4631`. For the Heltec T1 (`t1`) and T096 (`t096`) a bootloader that names its board is
checked (a T1 id is refused for the T096 and the other way round), but one that only says
"Heltec" is accepted for both. Without `--serial`, in a script or CI (no terminal), it lists the attached serials and
stops; in a terminal it offers the [board picker](#the-board-picker). The serial is the one in the
board's `/dev/serial/by-id/usb-EmberMesh_*_<SERIAL>-if00` name (or in its UF2 drive name,
`/dev/disk/by-id/usb-Adafruit_nRF_UF2_<SERIAL>-0:0`, if it is already in the bootloader).

It checks the UF2 file, does the 1200-baud touch if needed, waits for the drive, confirms the drive
reports the same serial, mounts it with `udisksctl` if needed (it needs `lsblk`, `stty` and
`udisksctl`), checks the bootloader's `INFO_UF2.TXT` as `backup` does (a Model or Board-ID of
another board is refused; one it does not know needs `--allow-unknown-bootloader`), copies the file and waits for the board to restart. If no EmberMesh USB port comes
back within 60 seconds it only warns, since bring-up images may not enumerate. If the
image is not built yet, `flash` builds it first; a failed build stops before the board is touched. An
image that is already in the output folder is used if it reports the version that a build would give
it now, and `flash` prints its version and age: after a `git pull` add `--build` to rebuild it. An
image of another version, such as one built for a [pre-release](building.md#the-version), is built
again, and `flash` says so. An ESP32-S3 image is only built by itself when `EM_OTA_PUBKEY` is set,
because without a key it accepts unsigned updates from anyone in range; `--build` builds it anyway. For the nRF54L15 the same command runs `elf-guard.py` and
`tools/nrf54-flash.sh` (see [XIAO nRF54L15](#xiao-nrf54l15-swd)); back up first.

To do it by hand, follow the steps below.

### Windows

`cargo xtask` runs on Windows with the same commands and the same checks. **On Windows it
has only been tested with a Heltec T1 so far**, not with the other boards, the nRF54L15 or the ESP32-S3,
and not `restore` or `recover`: back up first, and use Linux or the [web flasher](#web-flasher) if you
cannot risk the node. What to install: [building.md](building.md#windows).

- Boards are still chosen by `--serial` only, never by a COM port or drive letter. Windows has no
  `/dev/serial/by-id`, so xtask makes the same names from what Windows reports about each USB
  device, and shows the port with them: `COM7 (usb-EmberMesh_EmberMesh_Companion_<SERIAL>-if00)`.
- To find a serial, leave out `--serial`: in a terminal the [board picker](#the-board-picker) lists
  the boards.
- The Heltec V3 takes `--port COMn` (Device Manager shows the number, under "Ports (COM & LPT)"). The
  port must be a CP210x, and xtask checks before each step that it is still the same device.
- Do not unplug, replug or swap boards during an operation. `espflash` and `esptool` open an ESP32-S3
  as `COMn`, which does not say which board it is: xtask reads the MAC before and after each step and
  stops if it differs, but it cannot rule out that a board swapped in between was written or erased.
- The bootloader's drive needs a drive letter. Windows normally gives it one. Close Explorer windows
  and serial terminals that use the board.
- Backup directories and files are open to your user and the system only. xtask sets that access
  list and reads it back, and refuses a drive that cannot keep it (FAT and exFAT USB sticks). An
  encrypted `.embackup` file may go on such a drive. Do not put a backup in a folder that OneDrive
  or another service syncs: that uploads the private keys in it. While a backup runs, its directory
  and the ones above it cannot be renamed.
- Ctrl-C and closing the console window remove an unfinished backup. A logoff or a shutdown may not:
  Windows can end xtask without warning. Then delete the unfinished directory (it has no `.crc`)
  yourself.
- If `espflash.toml`, `espflash_ports.toml` or `esptool.cfg` is in `%LOCALAPPDATA%` or a directory
  above it, xtask refuses to run those tools, since they could read it.

### The board picker

In a terminal, `flash`, `backup`, `restore` and `recover` without `--serial` list the boards that are
plugged in and ask which one. The list names each board by its USB serial (nRF52840), probe selector
`VID:PID:SERIAL` (nRF54L15) or MAC (ESP32-S3), with its `/dev/serial/by-id` name, never a
`/dev/ttyACMn`. Only boards of the chip of the `<board>` you typed are numbered; the rest are listed
under "Not offered" with the reason, and so are serial ports xtask does not know (stock firmware,
ZephCore). With exactly one match it is still shown and you confirm it. Before anything is written
the summary names the board you typed, the serial or MAC and what USB says it is (for `restore` and `recover`, also the backup directory, and for `recover` how far it erases), and asks
`Proceed? [y/N]`; anything but `y` stops with nothing written. `q` quits at any prompt.

```
$ cargo xtask flash xiao companion
Boards found for xiao-nrf52840:
  1) 0123456789ABCDEF  EmberMesh Companion, EmberMesh firmware running
       type: nRF52840, board type unknown (USB cannot tell it)
       port: /dev/serial/by-id/usb-EmberMesh_EmberMesh_Companion_0123456789ABCDEF-if00
Not offered:
  - AA:BB:CC:DD:EE:01  USB JTAG/serial debug unit (ESP32-S3): not a xiao-nrf52840 board
Only one matching board is connected.
About to flash companion (xiao_nrf52840_companion):
  board     xiao-nrf52840 (nRF52840)
  serial    0123456789ABCDEF
  detected  EmberMesh Companion, EmberMesh firmware running; nRF52840, board type unknown (USB cannot tell it)
  port      /dev/serial/by-id/usb-EmberMesh_EmberMesh_Companion_0123456789ABCDEF-if00
  note      USB cannot tell the board type; `xiao-nrf52840` is what you named, so check it is right
Proceed? [y/N]
```

What xtask can tell, from the USB ids and strings alone (it opens no port): EmberMesh firmware on an
nRF52840 board (`2fe3`, manufacturer `EmberMesh`) or the Adafruit UF2 bootloader (`239a`, product "nRF UF2", and its drive present) is an
nRF52840 board; the XIAO's CMSIS-DAP probe (`2886:0066`, "nrf54") is an nRF54L15 (`xiao54` or
`xiao54lr`); the chip's own USB-Serial-JTAG port (`303a:1001`) is an ESP32-S3 (XIAO ESP32-S3,
RAK3112 or T-Deck). None of these says which board it is, so the type shows as unknown and the board
is the one you named: check the serial is that board's. The picker never offers the xiao54 default
probe for `xiao54lr`. For `xiao54` the default probe is a numbered choice, and it is what is used
when no probe is found, as before. With no terminal, or with `CI` or `EMBERMESH_NO_PROMPT` set to
any non-empty value, nothing is asked and nothing changes: `--serial` is required as above. Set
`EMBERMESH_NO_PROMPT=1` to keep the commands (and bare `cargo xtask`) scriptable from a terminal.

### Build and flash from a menu

`cargo xtask` with no arguments in a terminal (it used to print the usage; `cargo xtask help` still
does) or `cargo xtask menu` asks for the board, its type,
the role and the build, then builds and flashes through the same code as `cargo xtask build` and
`cargo xtask flash`, after one summary and `[y/N]`. Without a terminal, `cargo xtask` prints the
usage as before and `menu` is an error. It offers node images only (no foreign files, `maint` or
`wipe`, bench variants, `--backup`, `--erase-data`, or bootloader options). The nRF54L15 can be built
as the release or the DEV variant (flagged). An ESP32-S3 build is signed or not by `EM_OTA_PUBKEY`;
without it the summary says `DEV, UNSIGNED` and warns that it accepts unsigned updates; with it, it
says the image is signed with that key, and a stand-in or throwaway key is not for a node in use. The
summary also reminds you that an ESP32-S3 node running another image needs `cargo xtask backup`
and then `flash --backup <dir>`, which the menu does not do. Images of an untested board (RAK3112, the Heltec WiFi LoRa 32 boards, SenseCAP Solar Node P1, T114, Wio Tracker L1, WisMesh Tag, ThinkNode M3 and M1, T-Echo Lite) say so, and the LR2021 carrier's, which
are built but not released, say that.

```
$ cargo xtask
Connected boards:
  1) 0123456789ABCDEF  EmberMesh Companion, EmberMesh firmware running
  ...
Which board? [1-2, q to quit] 1
USB shows a nRF52840; which board is it?
  1) xiao-nrf52840
  ...
Board type? [1-6, q to quit] 1
Roles for xiao-nrf52840:
  1) repeater
  2) companion
  ...
Role? [1-6, q to quit] 2
Build:
  1) release
About to build and flash companion (xiao_nrf52840_companion):
  ...
Build, then write it to this board? [y/N] y
```

A node that runs another firmware still needs the existing steps (`--backup`, `--foreign`).

### 1. Enter the bootloader

Use either method.

**1200-baud touch** (works while EmberMesh or ZephCore is running). Open the board's USB serial
port at 1200 baud, then close it:

```sh
python3 -c "import serial; serial.Serial('/dev/serial/by-id/<your-board>', 1200).close()"
```

**Double-tap.** Press the reset button twice quickly. On the Heltec T1, double-click the power
button.

A third way, while EmberMesh is running: send `start dfu` to the CLI. The node replies
`OK - rebooting to UF2 DFU` and reboots into the bootloader. Remote admin can send it too.

To update a node without a cable, use BLE DFU instead: see [ota.md](ota.md#nrf52840-boards-ble-dfu).

A USB drive appears.

### 2. Copy the image

```sh
cp fw-nrf/out/xiao_nrf52840_repeater.uf2 /path/to/the/UF2/drive/
```

The drive disappears and the board reboots into the new firmware.

If more than one board is plugged in, check which serial port and which drive belong to the board
you mean to flash before you copy. Use the `/dev/serial/by-id/` path, not `/dev/ttyACM0`. A UF2
copied to the wrong board's drive replaces that board's firmware.

### 3. Check

Open the serial port at any speed (it is USB CDC) and press Enter. A repeater, room server or
sensor prints the text CLI. Type `ver`:

```text
ver
EmberMesh v1.19.0.1 (Build: 7 Dec 2026)
```

A companion talks the companion protocol on the port and in BLE. A KISS image speaks raw KISS
frames, with no text and no echo.

If the console shows nothing, send an empty line first: the first line sent after the port opens
can be dropped.

## nRF52840 backup, restore and recover

These boards have no debug probe, so the tools work through the UF2 bootloader and a small tool
image called `maint`. The three commands are:

```text
cargo xtask backup  <board> --serial <SERIAL> <dir>
cargo xtask restore <board> --serial <SERIAL> <dir> [options]
cargo xtask recover <board> --serial <SERIAL> <dir>
```

`<board>` is the name of any nRF52840 board in `cargo xtask list`, or its short name, such as `xiao` or `t1`.
`--serial` is required (in a terminal, without it you get the [board picker](#the-board-picker)) and the board is never guessed. Find the serial as described in
[The quick way](#the-quick-way-cargo-xtask-flash). `<dir>` is the backup directory, for example
`~/em-backup/xiao`.

The commands need `git` and, on Linux, `lsblk`, `stty` and `udisksctl` (the same as
`cargo xtask flash`). On Windows see [Windows](#windows). Only one process may use the board's serial port at a time.

**Why a `maint` image.** The UF2 bootloader only accepts writes below `0xEA000`, so you cannot put
data back by copying a UF2 file. The identity and settings are data, and on the XIAO, SenseCAP Solar Node P1, Wio Tracker L1, ThinkNode M1 and T-Echo
the contacts live in the external flash, which a UF2 cannot reach at all. `maint` is a small app
that reads and writes these areas over USB. The tool flashes it for you, then puts an app back.
If it is not built yet, the commands build it first (`--app <role>` builds that role's image too). One
that is there is used, and its age is printed. To rebuild it, for example after a `git pull`:

```sh
cargo xtask build xiao maint
```

### Back up an nRF52840 board

Run this while the board runs the firmware you want to keep, for example stock ZephCore. The board
does not need to be in the bootloader: the tool does the 1200-baud touch itself.

```sh
cargo xtask backup xiao --serial <SERIAL> ~/em-backup/xiao
```

The directory must be empty or not exist yet, and must be outside any git work tree or ignored by
git (backups hold private keys). The tool does this:

1. enters the bootloader and checks that the drive reports your serial and that the bootloader
   (`INFO_UF2.TXT`) belongs to this board;
2. reads the running app from the bootloader's `CURRENT.UF2`;
3. flashes `maint` in place of the app;
4. reads each data area twice and compares both reads with the SHA-256 the board computes;
5. writes `board.txt` and then `.crc`, the manifest, last;
6. flashes the app back.

It ends with `backup ok: <dir>`. If the data was saved but putting the app back failed, the error
says so and gives the `restore ... --app backup` command that finishes the job.

| File | What |
|---|---|
| `app.bin` | The app from its base (`0x27000` on the XIAO, the T1000-E, the SenseCAP Solar Node P1 and the Wio Tracker L1, `0x26000` on the others) up to `0xD0000` |
| `bond.bin` | The bond store at `0xD0000` (16 KiB) |
| `lfs.bin` | The `/lfs` volume at `0xD4000` (128 KiB): identity, prefs, repeater files |
| `ext.bin` | The external QSPI flash (2 MiB): contacts and channels. XIAO, SenseCAP Solar Node P1, Wio Tracker L1, T-Echo and ThinkNode M1 only |
| `board.txt` | The board, the chip, `device=` (the node's 16-digit USB serial) and what the bootloader said it was |
| `.crc` | SHA-256 and size of each file |

The tool makes the files mode 600 and the directory mode 700. Keep them private and do not commit
them.

It refuses, and writes nothing to the board, when:

- `--serial` is missing, or the drive reports a different serial;
- the bootloader names a different board family (for example a RAK Board-ID with `<board>` set to
  `xiao`);
- the bootloader's Board-ID is one the tool does not know. If you are sure it is your board, add
  `--allow-unknown-bootloader`; the ID is then recorded in `board.txt`;
- the directory is not empty, or git could track it. If `git` is not installed the tool cannot
  tell, and stops unless `EMBERMESH_ALLOW_NO_GIT=1` is set (the older name `NRF54_ALLOW_NO_GIT=1`
  still works when the new one is unset);
- the board has no app (a blank app area), or it is still running `maint` from an interrupted run.

### Restore

`restore` puts a backup back on the same board:

```sh
cargo xtask restore xiao --serial <SERIAL> ~/em-backup/xiao
```

In order, it:

1. verifies a private copy of the backup (manifest, `board.txt`, no symlinks). Nothing touches the
   board before this passes;
2. takes a safety backup of the board as it is now into `<dir>.before-<UTC>` next to the backup
   (for example `~/em-backup/xiao.before-20261130T002405Z`), or into the directory you give with
   `--safety-backup <dir>`. If this fails, nothing is changed;
3. flashes `maint` and writes only the sectors that differ, in the order `ext.bin`, `bond.bin`,
   `lfs.bin`, then compares the SHA-256 of each area;
4. puts an app on and restarts the board.

The app step is chosen with one of these (not together):

| Option | The board gets |
|---|---|
| none, or `--app backup` | The backup's `app.bin`. Without the option, a backup with no `app.bin` is an error that asks you to choose |
| `--app none` | No app. The board stays in the bootloader (UF2 drive) so you can flash one |
| `--app <role>` | The built image for this board from `fw-nrf/out/`: `companion`, `repeater`, `room-server`, `sensor` or `kiss`. Build it first |
| `--image <file>` | The UF2 file you name. It must be an app for this board, inside the app area (from the board's base up to `0xD0000`) |
| `--data-only` | The app that was on the board before the restore. Only the data changes |

`--app` and `--image` cannot be combined, and `--data-only` cannot be combined with either.

Examples:

```sh
# Go back to the app you backed up (stock ZephCore, if that is what you backed up)
cargo xtask restore xiao --serial <SERIAL> ~/em-backup/xiao

# Restore the data, keep the EmberMesh that is running now
cargo xtask restore xiao --serial <SERIAL> ~/em-backup/xiao --data-only

# Restore the data, then run a repeater image built from this tree
cargo xtask restore xiao --serial <SERIAL> ~/em-backup/xiao --app repeater

# Restore the data, then flash a ZephCore UF2 you downloaded
cargo xtask restore xiao --serial <SERIAL> ~/em-backup/xiao --image ~/zephcore-xiao.uf2
```

Restore also stops, with nothing written, when:

- the backup does not verify, or has no `board.txt`, or `board.txt` names another board;
- the backup lacks a data area this board has (a restore needs every one);
- the backup was read from another node. A backup holds one node's identity, so restoring it on a
  different node would give two nodes the same key. Add `--clone-identity` only if you mean that;
- the directory for the safety backup is not empty or is in a git work tree;
- the board's watchdog is already running and too short to cover a flash erase (`maint` then
  refuses writes). Unplug the board, plug it in, double-tap reset, and run the command again;
- the bootloader checks fail, as for `backup` (`--allow-unknown-bootloader` applies here too).

### Recover

`recover` is `restore` for a board you cannot enter from its own app, for example one that does not
start. Put the board in the bootloader yourself first: double-tap reset (on the Heltec T1,
double-click the power button) so the UF2 drive shows. Then run:

```sh
cargo xtask recover xiao --serial <SERIAL> ~/em-backup/xiao
```

It takes a safety backup and writes the data like `restore`, then puts back the backup's
`app.bin`. A backup with no `app.bin` leaves the board in the bootloader. It accepts
`--clone-identity` and `--allow-unknown-bootloader`, and none of the app options. The
`--restore-full` and `--stock-hex` options belong to the nRF54L15 and are refused here. Neither
`restore` nor `recover` erases the whole chip.

### If a run stops part-way

If a run stops after `maint` was flashed, the board is left running `maint`, not your app. Run the
same command again. A failed `restore` also prints where the
safety backup is.

After an interrupted run there is no app of the board's own to put back, so `--data-only` ends with
an error once the data is restored. Name the app: `--app backup` or `--image <file>`. The earlier
run's safety backup (`<dir>.before-*`) may hold the app too.

### Limits

- **Hostile boards.** A hostile or modified board can report any USB serial and Board-ID, and the
  host cannot tell. The checks (serial, Board-ID, `board.txt`, the `maint` reply against the board's
  layout) catch mistakes, not an attacker with the board in hand.
- **Going back with a downloaded UF2.** `--image <stock ZephCore UF2>` has not been tested on
  hardware. The reliable way to return to stock ZephCore is a backup of it taken before you flash
  EmberMesh.
- **The GDFU bootloader (these tools untested with it).** `cargo xtask` does not install it, back
  it up specially or recognise it. Releases carry GDFU packages for six board builds
  ([ota.md](ota.md#nrf52840-with-the-gdfu-bootloader)); only the XIAO nRF52840 Sense package for 915
  MHz is tested on hardware (one board, updated from an older GDFU). On a board with GDFU, an OTAFIX
  package replaces it only when the Board-ID matches and the drive shows the same SoftDevice.
  EmberMesh has no OTAFIX package for the RAK4631, T114 or Solar Node. Backup, flash and restore go
  through the UF2 drive as before, and are as safe as the GDFU bootloader's own UF2 mode.
- **ESP32-S3.** These nRF52840 steps do not apply to ESP32-S3 boards. They have their own commands:
  see [ESP32-S3 backup, restore and recover](#esp32-s3-backup-restore-and-recover).
- **No whole-chip erase.** The firmware keeps identity, settings and bonds outside the app area,
  and none of these commands touches UICR.

## Coming from another firmware

On any nRF52840 board, the first EmberMesh image after Meshtastic, Arduino MeshCore or another
firmware that is not ZephCore may find that firmware's data where its internal `/lfs` volume
starts (`0xD4000`). EmberMesh never formats data it does not recognise: the volume stays
unmountable, nothing is saved, and the boot console prints `WARNING: storage cannot be mounted:
...`. If the board ran other firmware, flash its wipe image
(`<board>_WIPE-identity-and-contacts.uf2`, published in the tools bundle) once, then the node
image. It erases identity, contacts and bonds, so back up first if you need them. A node that ran
ZephCore keeps its volume and needs no wipe.

## RAK3401 with the factory app

A RAK3401 may arrive running its factory Arduino app. After a 1200-baud touch its bootloader can
show no UF2 drive. In that case flash over serial DFU instead:

1. Get the DFU package `rak3401_1w_<role>-<tag>-ota.zip` from the release. If you build the image
   yourself, `cargo xtask build rak <role>` writes `rak3401_1w_<role>-ota.zip` to `fw-nrf/out/`.
2. Flash it on the board's serial port:

   ```sh
   adafruit-nrfutil dfu serial --package rak3401_1w_repeater-v1.19.0.2-ota.zip \
     -p /dev/serial/by-id/<the bootloader's port> -b 115200
   ```

Once EmberMesh is running, later updates use the normal UF2 drive.

The same applies to any nRF52840 board coming back from stock MeshCore (or another app on
Adafruit's nRF52 Arduino core): its 1200-baud touch opens the bootloader's serial-only DFU mode,
with no UF2 drive, so `cargo xtask flash`, `backup` and `restore` time out waiting for the drive.
Double-tap reset to get the drive; if that does not take, flash EmberMesh's own DFU package over
serial:

```sh
cargo xtask build techo companion          # writes fw-nrf/out/lilygo_techo_companion-ota.zip
adafruit-nrfutil dfu serial --package fw-nrf/out/lilygo_techo_companion-ota.zip \
  -p /dev/serial/by-id/<the bootloader's port> -b 115200
```

Then `cargo xtask restore <board> --serial <SERIAL> <backup> --data-only` puts the node's saved
data back if it needs it.

The RAK3401 needs UICR `NFCPINS` set so that P0.09 and P0.10 work as GPIO. The firmware sets it
once on first boot if needed, without an erase, which costs one extra reset.

## RAK4631

Tested on hardware (repeater): an in-place upgrade from ZephCore 1.17.4 kept the identity and
settings. `cargo xtask build` makes the images. Flash one as any nRF52840 board, with the full board
name (the app base is `0x26000`):

```sh
cargo xtask build rak4631 sensor
cargo xtask flash rak4631 sensor --serial <SERIAL>
```

- **Same bootloader identity as the RAK3401.** Check `--serial` against the board you mean to flash.
- **Radio.** The TCXO is driven at 3.3 V, as ZephCore does; MeshCore uses a lower voltage. LoRa TX
  works at 22 dBm on hardware. If the radio does not start on your unit, suspect this first.
- **UICR.** The user button is on P0.09, an NFC pin. Unlike the RAK3401 (whose radio sits on the
  NFC pins), the RAK4631 firmware never writes UICR `NFCPINS`. It only uses the button when the
  pins are already GPIOs (stock RAK and MeshCore images usually leave them that way). Otherwise the
  node has no button, and after `poweroff` only a reset or power cycle wakes it.
- **Sensors.** RAK1901 and RAK1906 modules in the WisBlock sensor slots are found at boot; see
  [differences.md](differences.md#boards).

## Seeed T1000-E

Tested on hardware (companion): it sends and receives on a real mesh, the LR1110 (firmware
`0x0307`) probes and configures cleanly, the battery reading works and the GPS sends NMEA data. The
repeater has no separate report, and a GPS position fix and a soak are not confirmed; please report
what you find. The companion and repeater are released, and `cargo xtask build` makes them too. The
`bringup_t1000e` image is dev only and never released. The board has an nRF52840, an LR1110 radio and an
AG3335 GPS, and no screen. Its bootloader is the Adafruit UF2 bootloader with SoftDevice S140
7.3.0, so the app base is `0x27000`, as on the XIAO. Flash with the full board name or the alias
`t1000e`:

```sh
cargo xtask build t1000e repeater
cargo xtask flash t1000e repeater --serial <SERIAL>
```

On new hardware, flash `bringup_t1000e` first (it never transmits) and check its radio, GPS and
battery output before you flash a node image.

- **Enter the bootloader by serial, not by the button.** Try the 1200-baud touch first, or send
  `start dfu` from the repeater CLI (see [Enter the bootloader](#1-enter-the-bootloader)).
  Holding the button while you plug the cable in rarely works: the bootloader expects the
  opposite button polarity to the one the board has. On the tested unit, button entry failed and
  the 1200-baud touch worked. The UF2 drive is labelled `T1000-E`.
- **From Meshtastic or another non-ZephCore firmware: flash the wipe image once, first.** Meshtastic's app
  code still sits where EmberMesh keeps its internal `/lfs` volume, so the volume cannot be
  mounted. EmberMesh never formats data it does not recognise, so nothing is saved: the node gets
  a new identity at every boot and loses its settings. Flash
  `seeed_t1000e_WIPE-identity-and-contacts.uf2` once (it erases `/lfs` and the bond store, checks
  that they are blank and reboots into the `T1000-E` drive), then the node image. The boot
  console says `WARNING: storage cannot be mounted: ...` while the problem
  is there. The wipe image never touches the bootloader or UICR; back up what you want to keep
  first.
- **Radio firmware.** The LR1110 has its own firmware. Below version `0x0303` it cannot use the
  MeshCore sync word, so it will not hear the mesh. EmberMesh does not update it (ZephCore ships
  an updater). The bring-up image prints the version.
- **Never write UICR.** The firmware does not, and you must not.

## Seeed SenseCAP Solar Node P1 and Heltec T114 (untested)

No one has run these images on hardware. Both boards are released, marked Untested, so expect bugs
and please report what you find. Each has the five node roles plus `maint` and `wipe`; GPS is on
every role but KISS. Flash with the full board name or the alias:

```sh
cargo xtask build solar-p1 repeater
cargo xtask flash solar-p1 repeater --serial <SERIAL>
cargo xtask build t114 repeater
cargo xtask flash t114 repeater --serial <SERIAL>
```

- **SenseCAP Solar Node P1** (`seeed-sensecap-solar`). A XIAO nRF52840 core with an SX1262 and an
  L76KB GPS on a solar carrier. Its bootloader has the XIAO's layout
  (S140 7.3.0, app base `0x27000`). The OTAFIX Solar build reports `Seeed Solar Node P1`, board id
  `nRF52840-SeeedSenseCAPSolarP1-v1`, drive `SENSECAP`: the tools accept that id only for the Solar
  Node and refuse it for every other board. Some units ship with the plain XIAO bootloader
  (`Seeed XIAO nRF52840`, `nRF52840-SeeedXiao-v1`, drive `XIAO-BOOT`), which the tools accept with a
  warning: they cannot tell it from a XIAO nRF52840, so check the board name and `--serial`. A XIAO
  image on the Solar Node (or the other way round) drives the wrong pins (a Solar image drives
  P0.02, the GNSS wakeup, high, which is the XIAO's user button to GND), so `flash` and `backup`
  print a warning naming both boards when the drive shows the XIAO identity. Its
  contacts and channels live on the XIAO's 2 MB QSPI flash, as in ZephCore, so an in-place upgrade
  from ZephCore keeps them, and `backup` saves `ext.bin`.
- **Heltec Mesh Node T114** (`heltec-t114`). SoftDevice S140 6.1.1, app base `0x26000`, as on the
  T1. Heltec's bootloader reports `HT-n5262` as its model and board id, and the drive is labelled
  `HT-n5262`. The tools accept that id (and one that names the T114) and refuse the ids of the
  T1 and the T096. `HT-n5262G` (Heltec's T096 id) is the T096's and is refused for the T114 and
  the T1 even with `--allow-unknown-bootloader`. The T114 runs headless: the TFT stays
  off.
- **From Meshtastic or another incompatible firmware: flash the wipe image once, first**, as on
  the [T1000-E](#seeed-t1000-e). This is only for a node migrating from foreign firmware
  whose data EmberMesh cannot mount (the boot console says `WARNING: storage cannot be mounted:
  ...`). Never for an EmberMesh update, and not when coming from ZephCore, whose files EmberMesh
  reads in place: the wipe erases the node's identity, contacts, channels and settings
  (the `/lfs` volume), the BLE bonds and, on the Solar Node, the external flash too. Flash
  `seeed_sensecap_solar_WIPE-identity-and-contacts.uf2` or
  `heltec_t114_WIPE-identity-and-contacts.uf2` once (it checks that everything is blank and
  reboots into the UF2 drive; if the Solar Node's external flash does not answer, it stops and no
  drive appears), then the node image. Back up what you want to keep first.
- **Never write UICR.** The firmware does not, and you must not. On the Solar Node this is why the
  Grove I2C port (on the NFC pins) is not used.

## Seeed Wio Tracker L1 and RAK WisMesh Tag (untested)

No one has run these images on hardware. Both boards are released, marked Untested, so expect bugs
and please report what you find. Each has the five node roles plus `maint` and `wipe`; GPS is on
every role but KISS. Flash with the full board name or the alias:

```sh
cargo xtask build wio-l1 repeater
cargo xtask flash wio-l1 repeater --serial <SERIAL>
cargo xtask build wismesh-tag repeater
cargo xtask flash wismesh-tag repeater --serial <SERIAL>
```

- **Seeed Wio Tracker L1** (`seeed-wio-tracker-l1`; the L1 Pro is the same board in a case).
  SoftDevice S140 7.3.0, app base `0x27000`. The bootloader reports board id `TRACKER L1`
  (drive `TRACKER L1`): the tools accept it only for this board and refuse it for every other,
  and refuse other boards' ids for this one.
  - **Do not flash a Wio Tracker L1 1W.** It is a different product and not supported: its radio and
    1 W amplifier have their own power switch and it has no receive-enable line. Its bootloader
    reports the same `TRACKER L1` as shipped, so the tools cannot tell them apart; `flash` and `backup`
    print a warning.
    An id that says `1W` is refused.
  - Contacts and channels live on the 2 MB QSPI flash, as in ZephCore, so an in-place upgrade from
    ZephCore keeps them, and `backup` saves `ext.bin`.
  - The OLED is not driven. It may keep showing the previous firmware's picture until you
    power-cycle the board.
- **RAK WisMesh Tag** (`rak-wismesh-tag`). SoftDevice S140 6.1.1, app base `0x26000`. The
  OTAFIX bootloader reports board id `WisMesh-Tag` (its drive is still labelled `RAK4631`): the
  tools refuse it for every other board. A factory Tag has the RAK4631's own bootloader
  (`WisBlock-RAK4631-Board`). The tools accept that for `wismesh-tag` and for `rak4631`, with a
  warning for both, because they cannot tell the two boards apart.
  - **Never flash a Tag as `rak4631`.** The tools cannot stop you when the Tag has the RAK4631's
    bootloader, and the radio's oscillator voltage and the GPS power differ. The Tag's debug pins are
    inside the sealed case, so a damaged bootloader is very hard to recover.
- **From Meshtastic or another incompatible firmware: flash the wipe image once, first**, as on
  the [T1000-E](#seeed-t1000-e), only if the boot console says
  `WARNING: storage cannot be mounted: ...`. Never for an EmberMesh update or coming from ZephCore.
  Back up first: `seeed_wio_tracker_l1_WIPE-identity-and-contacts.uf2` or
  `rak_wismesh_tag_WIPE-identity-and-contacts.uf2` erases the identity, contacts, channels,
  settings and BLE bonds and, on the L1, the external flash.
- **Never write UICR.** The firmware does not, and you must not. As on the RAK4631, the Tag's
  button (an NFC pin) works only if the bootloader or an earlier firmware left the pin a GPIO.

## Elecrow ThinkNode M3 (untested)

No one has run these images on hardware. The board is released, marked Untested, so expect bugs and
please report what you find. It has an nRF52840, an LR1110 radio, a GPS, one button and no screen,
and charges and talks USB over a magnetic cable. Its bootloader layout is SoftDevice S140 6.1.1,
app base `0x26000`. It has the five node roles plus `maint` and `wipe`; every role but KISS
supports the GPS. A repeater and a room server start with it on. A companion and a sensor start
with it off: turn it on with `gps on` (or in the app).

```sh
cargo xtask build m3 repeater
cargo xtask flash m3 repeater --serial <SERIAL>
```

- **Enter the bootloader.** On a node running EmberMesh, `flash` does the 1200-baud touch itself.
  On any other firmware, do the touch by hand
  ([1. Enter the bootloader](#1-enter-the-bootloader)) or use the button: Elecrow's wiki says to
  hold it for 20 s (holding it for 10 s leaves the bootloader again). We have not verified this.
- **Stock bootloader.** Its drive is labelled `ELECROWBOOT`. The board id it reports is not known,
  so `flash` and `backup` refuse it until you add `--allow-unknown-bootloader`. Check the board and
  `--serial` first. `flash --foreign` does not take that option: install the OTAFIX bootloader
  (below) before you use it. Take a backup first and restore the data afterwards, as in
  [ota.md](ota.md#nrf52840-boards-ble-dfu): the install can damage the node's data. Please send us its `INFO_UF2.TXT` (from the drive) in your test report.
  Its USB name is not known either, so `flash` may not find its drive (it looks for
  `/dev/disk/by-id/usb-Adafruit_nRF_UF2_*`). Then stop, and report the name the drive does have.
- **Waking from power-off.** The OTAFIX source says its button pins are reversed from the stock
  bootloader's, so on a stock unit, waking with the button may land in the bootloader instead. Leave
  it by holding the button for 10 s (Elecrow's wiki) or by unplugging, and report it.
- **OTAFIX bootloader.** It reports `ELECROW ThinkNode-M3`, board id `nRF52840-ThinkNode-M3-v1`,
  drive `ThinkNodeM3`. The tools accept that for this board only. The ids of the ThinkNode M1 and
  M6 are refused.
- **From Meshtastic: flash the wipe image once, first.** Its app code sits where EmberMesh keeps
  `/lfs`, so the volume cannot be mounted: the node then gets a new identity at every boot (the boot
  console says `WARNING: storage cannot be mounted: ...`). Flash
  `elecrow_thinknode_m3_WIPE-identity-and-contacts.uf2` once, then the node image. The wipe erases
  the identity, contacts, channels, settings and BLE bonds, so back up what you want to keep first.
  Do not wipe for an EmberMesh update or when coming from ZephCore.
- **Radio firmware.** The LR1110 has its own firmware. Below version `0x0303` it cannot use the
  MeshCore sync word, so it will not hear the mesh. EmberMesh does not update it.
- **If the radio does not start**, suspect the oscillator voltage (3.3 V here) and report it.
- **Never write UICR.** The firmware does not, and you must not.

## Elecrow ThinkNode M1 (untested)

No one has run these images on hardware. The board is released, marked Untested, so expect bugs and
please report what you find. It is wired much like the LilyGo T-Echo: an nRF52840, an SX1262, the
same e-paper and front light, a GPS and a 2 MB flash for contacts and channels, and a buzzer. Its
bootloader layout is SoftDevice S140 6.1.1, app base `0x26000`. It has the five node roles plus
`maint` and `wipe`; every role but KISS supports the GPS.

```sh
cargo xtask build m1 companion
cargo xtask flash m1 companion --serial <SERIAL>
```

- **Enter the bootloader.** On a node running EmberMesh, `flash` does the 1200-baud touch itself.
  On any other firmware, do the touch by hand
  ([1. Enter the bootloader](#1-enter-the-bootloader)) or double-tap reset. We have not verified
  this on an M1.
- **Stock bootloader.** Its drive is labelled `ELECROWBOOT`, **the same as the ThinkNode M3's**, so
  the label does not tell you which board it is. The board id it reports is not known, so `flash`
  and `backup` refuse it until you add `--allow-unknown-bootloader`. Check the board and `--serial`
  first. `flash --foreign` does not take that option: install the OTAFIX bootloader (below) before
  you use it. Take a backup first and restore the data afterwards, as in
  [ota.md](ota.md#nrf52840-boards-ble-dfu): the install can damage the node's data. Please send us
  its `INFO_UF2.TXT` (from the drive) in your test report.
- **OTAFIX bootloader.** It reports `ELECROW ThinkNodeM1`, board id `nRF52840-ThinkNodeM1-v1`, drive
  `ThinkNodeM1`, and `TNM1_DFU` over Bluetooth. The tools accept that for this board only. The ids
  of the ThinkNode M3 and M6 are refused.
- **GPS.** It works on hardware V1.0. V2.0 has another receiver, which these images leave in reset:
  the node works, without a GPS.
- **Buttons.** The page button turns the pages; held while the board resets, it opens the
  bootloader. The function button switches the front light on, and wakes the board from power-off.
- **From Meshtastic: flash the wipe image once, first**, as for the
  [ThinkNode M3](#elecrow-thinknode-m3-untested):
  `elecrow_thinknode_m1_WIPE-identity-and-contacts.uf2`, then the node image. The wipe erases the
  identity, contacts, channels, settings and BLE bonds, so back up what you want to keep first.
- **If the radio does not start**, suspect the oscillator voltage (1.8 V here) and report it.
- **Never write UICR.** The firmware does not, and you must not.

## LilyGo T-Echo Lite (untested)

No one has run these images on hardware. The board is released, marked Untested, so expect bugs and
please report what you find. **It is not a T-Echo**: the radio, the screen (192x176) and most pins
differ, and a T-Echo image drives the wrong ones. It has an nRF52840, an SX1262, one button and an
optional GPS module. Its bootloader layout is SoftDevice S140 6.1.1, app base `0x26000`. It has the
five node roles plus `maint` and `wipe`; every role but KISS supports the GPS module.

```sh
cargo xtask build techo-lite companion
cargo xtask flash techo-lite companion --serial <SERIAL>
```

- **Enter the bootloader.** On a node running EmberMesh, `flash` does the 1200-baud touch itself.
  Otherwise press and release RST, wait until the LED lights, and press RST again (LilyGo's
  instructions; we have not tested them).
- **Bootloader.** LilyGo's own reports Model `Lilygo`, board id `T-Echo-Lite-nRF52840`, drive
  `NRF52BOOT`, and `AdaDFU` over Bluetooth. The tools accept that for this board only, refuse it for
  `lilygo-techo`, and refuse a T-Echo's bootloader for the Lite.
- **Keep that bootloader.** There is no OTAFIX build for the T-Echo Lite. Do not install the
  T-Echo's: it is for another board, and it does not take.
- **The version without a screen** ("T-Echo Lite Core") has the same bootloader and pins, and runs
  the same images.
- **Screen.** If the picture keeps ghosts of old pages, report it: LilyGo advises against the quick
  refresh that EmberMesh (as MeshCore and Meshtastic) uses.
- **GPS.** It needs LilyGo's L76K module. Without one the GPS commands work, but it never gets a fix.
- **From Meshtastic: flash the wipe image once, first**, as for the
  [ThinkNode M3](#elecrow-thinknode-m3-untested):
  `lilygo_techo_lite_WIPE-identity-and-contacts.uf2`, then the node image. The wipe erases the
  identity, contacts, channels, settings and BLE bonds, so back up what you want to keep first.
- **If the radio does not start**, suspect the oscillator voltage (3.0 V here) and report it.
- **Never write UICR.** The firmware does not, and you must not.

## Heltec T096

The Heltec Mesh Node T096 has the T1's bootloader layout (SoftDevice S140 6.1.1, app base
`0x26000`). Flash it as any nRF52840 board, with its own board name:

```sh
cargo xtask build t096 companion
cargo xtask flash t096 companion --serial <SERIAL>
```

- **Bootloader check.** The tools refuse a bootloader that names the T1 (`Heltec-T1`,
  `mesh-node-t1`) and accept one that names the T096 or only says "Heltec", so check the board
  name and `--serial`. A T1 image on a T096 (or the other way round)
  drives the wrong pins.
- **Transmit power.** The KCT8103L front end adds about 13 dB to the radio's setting. A new node
  starts at 9 dBm (about 22 dBm out); `set tx` stops at 22 dBm (about 28 dBm out, the board's
  rated maximum). Test at low power first, and keep to your region's limit, which may be far
  below the board's maximum.
- **Receive gain.** `set radio.fem.rxgain off` takes the front end's LNA out of the receive path
  (about 17 dB less sensitive, less current); `on`, the default, puts it back.
- **Button.** The one button pages forward (one tap) and back (two taps); three taps toggle the
  LEDs. A power-off wakes on this button, as in ZephCore. If a wake from power-off lands in the
  bootloader's BLE OTA mode (the T1's bootloader reads that button held at reset as "enter DFU"),
  press reset to leave it.

## Heltec T1 and T-Echo notes

- **T1 power button:** hold 3 s to switch on or off. After a power-off, wake the board with the
  bottom button (P0.14), not the top one. The bootloader reads the top button held at reset as
  "enter DFU".
- **T-Echo wake from power-off:** touch the pad, press reset, or plug in USB.
- Board-specific screens and buttons are listed in [differences.md](differences.md#boards).

## XIAO nRF54L15 (SWD)

The nRF54L15 has no UF2 bootloader and no USB device. You flash it over SWD with the XIAO's
on-board debug probe, using `probe-rs` and the `cargo xtask` commands `backup`, `flash`,
`restore` and `recover` (`cargo xtask backup xiao54 <dir>`; `--serial` is the optional probe
selector, but required on the AB Labs LR2021 carrier, see below). They never write UICR and never use whole-chip erase, except `recover`,
which is the one command that does (it erases first, on purpose). The shell scripts in
`fw-nrf/tools/` (`nrf54-backup.sh`, `nrf54-flash.sh`, `nrf54-recover.sh`) do the same and stay as
the fallback; the examples below show the xtask command first and the script second.

This board is newer than the nRF52840 ones. Hardware testing so far covered the companion
(BLE pairing, contacts, a 30-minute soak), repeater and KISS roles. A 12-hour soak, power
measurements and the downgrade check were still running or open when this was written. Back up
before you flash.

### What you need

- `probe-rs` with the `read` subcommand (the backup tool checks for it).
- The `.elf` and `.hex` from `fw-nrf/out/` (build with `cargo xtask build all`; see
  [building.md](building.md)).
- `git` (the backup command uses it to refuse to write into a tracked directory), and `python3`
  (the image guard `elf-guard.py` is still a Python script).
- A directory for the backup that is outside any git work tree, or ignored by git.

### The AB Labs XIAO LR2021 carrier (`xiao54lr`)

The AB Labs XIAO LR2021 carrier (board `ablabs-xiao-nrf54l15-lr2021`, alias `xiao54lr`) has a XIAO
nRF54L15 and an LR2021 radio. Its RRAM layout is the XIAO nRF54L15's, so the same windows are
backed up and restored. Its images are built but not released yet. Because the default probe is the
maintainers' SX1262 XIAO, and an image for the wrong radio drives pins against the other board's
outputs, every command on this board requires `--serial` and has no default:

```sh
probe-rs list                                   # find the carrier's probe
cargo xtask backup  xiao54lr ~/em-backup/lr2021 --serial 2886:0066:ABC12345
cargo xtask flash   xiao54lr repeater --serial 2886:0066:ABC12345
cargo xtask restore xiao54lr ~/em-backup/lr2021 --serial 2886:0066:ABC12345
cargo xtask recover xiao54lr ~/em-backup/lr2021 --serial 2886:0066:ABC12345 --restore-full
```

`NRF54_PROBE` is ignored for this board, and the maintainers' default probe is refused as a
`--serial`. The command prints the board and probe before it writes. Its backups must carry
`board.txt`, and the fallback `nrf54-*.sh` scripts are for the XIAO nRF54L15 only: use xtask here.

### The probe

All the commands (and the scripts) accept exactly one debug probe, and every `probe-rs` command is pinned to it. By
default it is the maintainers' test probe (the default of `NRF54_PROBE`, also set in `fw-nrf/tools/nrf54-common.sh`), so on your board the tools stop
with `expected exactly one probe ..., found 0`. To use your probe, run `probe-rs list`, then set
`NRF54_PROBE` to its `VID:PID:serial`:

```sh
probe-rs list
# [0]: Seeed Studio XIAO nrf54 CMSIS-DAP -- 2886:0066-1:ABC12345 (CMSIS-DAP)
export NRF54_PROBE=2886:0066:ABC12345      # drop the "-1" interface suffix
```

The value must be four hex digits, a colon, four hex digits, a colon and an alphanumeric serial,
with nothing else (no spaces, no leading `-`). Anything else stops the tool before it runs
`probe-rs`. Exactly one attached probe must match, so a second probe on the bench is fine but two
matching ones are not. Editing the scripts is not needed. This pin is on purpose: it stops a script
from writing to the wrong board. `PROBE_RS` cannot be changed either; `recover` (and `nrf54-recover.sh`) refuses
anything but the installed `probe-rs`.

### 1. Back up

```sh
cargo xtask backup xiao54 ~/em-backup/xiao54
# fallback: cd fw-nrf && bash --noprofile --norc tools/nrf54-backup.sh ~/em-backup/xiao54
```

(`--noprofile --norc` keeps your shell startup files out of the script.) The command refuses a
directory that already has files. It reads each region twice and compares the checksums, then
writes:

| File | What |
|---|---|
| `lfs.bin` | The `/lfs` volume at `0x14E000` (92 KiB): identity, prefs, contacts, channels |
| `bond.bin` | The bond store at `0x14A000` (16 KiB) |
| `full.bin` | The whole RRAM from `0x0` to `0x165000` |
| `board.txt` | The board and chip the backup was made for. Restore and recover refuse a backup for another board; a backup without it is accepted as a legacy `xiao54` backup only (never for `xiao54lr`). `nrf54-backup.sh` writes the `xiao54` one, and `nrf54-recover.sh` checks one if it is present. It records no device id, so a backup can be restored onto a different board of the same type, which gives that board this node's identity: restore only onto the node the backup came from |
| `.crc` | SHA-256 and size of each file; the recover tool refuses a backup without it |

These files contain the node's private key and BLE keys. The tool makes the files mode 600 and the
directory mode 700. Keep them private and do not commit them.

If you want to be able to go back to stock ZephCore, also put ZephCore's `zephyr.hex` for this
board in the backup directory as `stock.hex`, then list it in the manifest:

```sh
python3 -I fw-nrf/tools/words2bin.py --make-manifest ~/em-backup/xiao54 lfs.bin bond.bin full.bin board.txt stock.hex
```

That path is for a checkout of the repository. In the unpacked tools bundle it is `tools/words2bin.py`.

### 2. Flash

```sh
cargo xtask flash xiao54 repeater        # an image built in fw-nrf/out; add --dev for -dev
cargo xtask flash xiao54 --image fw-nrf/out/xiao_nrf54l15_repeater.elf   # or any ELF by path
# fallback: bash --noprofile --norc tools/nrf54-flash.sh out/xiao_nrf54l15_repeater.elf
```

The command (and the fallback script) does this:

1. copies the ELF and checks the copy with `elf-guard.py` (app window only, nothing in UICR);
2. checks that exactly one pinned probe is attached;
3. downloads with read-back verify, erasing only the sectors it writes (`/lfs` is untouched);
4. clears the leftover boot marker, and resets;
5. waits 60 seconds (`NRF54_ATTACH_WAIT_S=<seconds>` to change it), then tries to attach.

`--serial` is the optional probe selector `VID:PID:SERIAL` (for the script, `NRF54_PROBE`); it is required for `xiao54lr`. The command prints the board and probe before it writes. Neither backs up for you.

It ends with `flash ok, attach ok after 60s`. If the attach fails it says so; see
[Recovery](#recovery).

A boot that follows a flash, a debugger reset, `reboot` or a panic takes about 3 seconds longer
than a cold boot. The firmware resets itself once on purpose, because without that the chip's SWD
port can lock.

### 3. Check the console

The console is the board's USB serial port (UARTE20 through the on-board bridge), 115200 8N1. The
repeater, room server, sensor and KISS images use it. The release companion does not answer on the
cable; it talks BLE only, as ZephCore does. (The `-dev` companion also answers the companion
protocol on the cable.)

On the console, `start dfu` replies `Err: no DFU bootloader on this chip - flash over SWD`, and
`start ota` replies `Err: no OTA in this build - flash over USB`.

### Put the backup's app back (restore)

`restore` writes the backup's raw `full.bin` (the whole window `0x0` to `0x165000`: the image, the
bond store and `/lfs`) back at its base address. It checks the manifest first, never erases the whole
chip, and never reaches UICR. Use it to go back to what you backed up, for example to stock ZephCore:

```sh
cargo xtask restore xiao54 ~/em-backup/xiao54
```

It needs `full.bin` listed in the manifest (a `backup` always lists it), reads the image back to
verify it, clears the boot marker, resets, and then runs the same attach check as `flash` (after
`NRF54_ATTACH_WAIT_S`, default 60 seconds). There is no script for it. On this board `restore`
takes no `--app`, `--image`, `--data-only` or `--safety-backup` (those are nRF52840 options), and
`--clone-identity` and `--allow-unknown-bootloader` are refused.

What it leaves alone, compared with `recover`:

- `restore` writes exactly the window `0x0` to `0x165000`: the app, the bond store at `0x14A000`
  and `/lfs` at `0x14E000` come back as they were in the backup. Everything above `0x165000` in
  the RRAM, and UICR, is not touched. On the XIAO nRF54L15 used for testing, `0x165000` to the
  end of the RRAM (`0x17D000`) was erased (all `0xFFFFFFFF`), so nothing was lost, but another
  board may keep data there.
- `recover` erases the whole chip first, so that area is wiped too, and then restores only what
  the backup holds. Use `restore` when the chip works, and `recover` when it does not.

### Recovery

`recover` puts a node back from a verified backup (the script is `nrf54-recover.sh`):

```sh
cargo xtask recover xiao54 ~/em-backup/xiao54 --stock-hex
# fallback: bash --noprofile --norc tools/nrf54-recover.sh --backup ~/em-backup/xiao54 --stock-hex
```

Options: `--stock-hex` restores `stock.hex`; `--restore-full` restores `full.bin` instead. Use at
most one. With neither, no app image is restored, and the tool tells you to flash one before
booting.

What it does, after it has verified every file in a private copy:

1. erases the whole chip (this wipes identity and bonds, which is why the backup comes first);
2. restores the stock image if you asked for one;
3. writes `lfs.bin` back at `0x14E000`, reads it back and compares;
4. resets.

It refuses to run if `.crc` does not verify, or if a backup file is a symlink or has the wrong
size.

If SWD cannot be reached at all, unplug the board's USB cable and plug it in again, then retry.
A locked SWD port needs a power cycle before an erase-all works.

## ESP32-S3 (XIAO ESP32-S3 and RAK3112)

Several boards, one tool (the T-Deck and the Heltec WiFi LoRa 32 boards are listed below with them).
You flash over the chip's USB-Serial-JTAG port with `espflash`, through `cargo xtask`. The Heltec V3
is the exception: its USB port is a CP2102 bridge (see [its section](#heltec-wifi-lora-32-v3-heltec-v3-cp2102-port)).
Nothing needs a debug probe or a bootloader drive.

- **Seeed XIAO ESP32-S3 + Wio-SX1262** (8 MB flash) is the release board. Roles: `companion`,
  `repeater`, `room_server`, `sensor`, `kiss`, the uplink images `repeater-uplink` and
  `room-server-uplink` (their files are `xiao_esp32s3_repeater_uplink` and
  `xiao_esp32s3_room_server_uplink`), `observer`, and the bridge images `repeater-bridge-rs232` and
  `repeater-bridge-espnow` (`xiao_esp32s3_repeater_bridge_rs232` and
  `xiao_esp32s3_repeater_bridge_espnow`). All but the bridge images are released; the bridge images are not yet collected into releases ([bridges.md](bridges.md)).
- **RAK3112** (16 MB flash; it is the module on the RAK3312 core) has `repeater`, `room_server`,
  `sensor`, `kiss`, the two uplink images, the two bridge images, `observer` and `companion` (BLE,
  with the companion's WiFi as on the XIAO; untested on hardware). Its images are released, marked Untested: not soaked yet, so do not put one on a node you rely on.
- **LilyGo T-Deck** (`lilygo-tdeck`, alias `tdeck`; 16 MB flash, the RAK3112's partition table)
  has one image, `companion` (`lilygo_tdeck_companion`), with the on-device UI. It is released.
  Flash it over USB with `cargo xtask`. A release also publishes a signed
  `lilygo_tdeck_companion-<tag>.ota`, which the device's own Firmware update app installs (web upload, a URL,
  Bluetooth or its live hotspot; see [ota.md](ota.md#lilygo-t-deck)).
- **Heltec WiFi LoRa 32 V3, V4 and V4-R8** (`heltec-v3`, `heltec-v4`, `heltec-v4r8`; aliases `hv3`,
  `hv4`, `hv4r8`) have `companion`, `repeater`, `room_server`, `sensor`, `kiss` and `observer`. Their
  images are released, marked Untested. They run headless: the display stays off. There is no light
  sleep, no GPS and no uplink or bridge image. The companion has BLE only on the V3 and V4 and also
  the companion's WiFi on the V4-R8. The V3 has 8 MB flash and no PSRAM, the V4 16 MB and 2 MB PSRAM,
  the V4-R8 16 MB and 8 MB PSRAM. The V3 has its own partition table (ZephCore's V3 offsets), the
  V4 and V4-R8 the RAK3112's.
- **LilyGo T-Beam 1W** (`lilygo-tbeam-1w`, alias `tbeam1w`; 16 MB flash, 8 MB octal PSRAM, the
  RAK3112's partition table) has the RAK3112's images: `companion` (BLE and the companion's WiFi),
  `repeater`, `room_server`, `sensor`, `kiss`, the two uplink images, the two bridge images and
  `observer`. The repeater, room server and sensor have light sleep. Released. It
  runs headless, without the GPS. See [its section](#lilygo-t-beam-1w).
- **B&Q Station G2** (`station-g2`, alias `g2`; 16 MB flash, 8 MB octal PSRAM, the RAK3112's
  partition table) has `companion` (BLE and the companion's WiFi), `repeater`, `room_server`,
  `sensor`, `kiss`, `observer`, the two uplink images and the ESP-NOW bridge image (not in the
  releases: build it locally). There is no RS232 bridge image. The repeater, room server and sensor
  have light sleep. Released, marked Untested. See [its section](#bq-station-g2).
- **LilyGo T-Beam Supreme** (`lilygo-tbeam-supreme`, alias `tbeams3`; SX1262 version only; 8 MB
  flash, the Heltec V3's partition table) has `companion` (BLE only), `repeater`, `room_server`,
  `sensor`, `kiss` and `observer`. The repeater, room server and sensor have light sleep. Released,
  marked Untested. See [its section](#lilygo-t-beam-supreme).

A release publishes, for the XIAO ESP32-S3, a `xiao_esp32s3_<role>-<tag>-merged.bin` for every role (the
whole flash, for a USB flash) and a signed `xiao_esp32s3_<role>-<tag>.ota` for the companion, repeater,
room server, their `_uplink` images and the observer (for [OTA updates](ota.md)). The bridge images
are not in the releases: build them locally. The other ESP32-S3 boards' images are released too,
all but the LilyGo T-Beam 1W's and the T-Deck's marked Untested. To flash with `cargo xtask`, build the images (see [building.md](building.md#esp32-s3-toolchain)); they land
in `fw-esp/out/`.

### What you need

- The toolchain from [building.md](building.md#esp32-s3-toolchain): `espflash` 4 or newer, and
  `esptool` 5 or newer. `esptool` clears the chip's download-mode flag before every reset that xtask
  makes, so a flashed or backed-up board starts its firmware instead of the ROM loader. The commands
  stop early with an install hint if either tool is missing or too old.
- Linux, or [Windows](#windows) (not tested with an ESP32-S3 board yet), with the board plugged in over USB.
- The board's MAC address, for `--serial`.

### Dev builds accept updates from anyone

**An ESP32-S3 image you build without `EM_OTA_PUBKEY` is a dev build: it installs WiFi updates
without checking who made them.** The build examples on this page make dev builds unless you set
that key.

`start ota` opens an update hotspot on a companion, repeater or room server, with no password by
default. While it is open (20 minutes at most), anyone in WiFi range can put their own firmware on a
dev build. That firmware can read the node's private key. On an observer or an uplink image,
`start ota` opens the upload page on your own network instead, to anyone on that network.

For a node you use, do one of these:

- Install the release image with the [web flasher](#web-flasher), if it lists your board and role.
  Release images only accept updates signed with the release key.
- Build with your own key, and sign your updates with it: see
  [OTA packages](building.md#ota-packages).
- Never use `start ota` on the node. Update it over USB.
- On a repeater or room server, send `set ota.ap password` before `start ota`. The hotspot then has
  a new password each time, which the reply to `start ota` shows. See [ota.md](ota.md#dev-builds).

The sensor and KISS modem images have no WiFi update, so this does not affect them. The T-Deck's
hotspot always has a password.

### Find the board

`--serial` is required, and it is the board's MAC address, written `AA:BB:CC:DD:EE:FF` (12 hex
digits without colons also work). xtask finds the board by that MAC in `/dev/serial/by-id`; it
never picks a board for you, and never uses `/dev/ttyACMn`:

```sh
ls /dev/serial/by-id/
# usb-Espressif_USB_JTAG_serial_debug_unit_AA:BB:CC:DD:EE:FF-if00
```

The MAC is the part between `unit_` and `-if00`. Before every job xtask asks the board what it is
and stops, without writing, unless it is an ESP32-S3 with that MAC and the flash size of the board
you named. Exactly one port may match the MAC.

If no port shows up, the firmware on the board may not use the USB-Serial-JTAG port. A stock
ZephCore XIAO companion uses the native USB port instead. **Hold the BOOT button while you plug the
board in** (or send `start dfu` on its console). The ROM loader then shows the port, and you run the
command again.

#### Heltec WiFi LoRa 32 V3 (`heltec-v3`, CP2102 port)

The V3 has no USB-Serial-JTAG port: its USB connector goes through a CP2102 USB-UART bridge, whose
`/dev/serial/by-id` name carries no MAC. Give both `--serial` (the MAC) and `--port` (the bridge's
by-id path); `--port` is refused for every other board. Never use `/dev/ttyUSBn`. Without both
options the command stops before it touches anything.

```sh
ls /dev/serial/by-id/
# usb-Silicon_Labs_CP2102_USB_to_UART_Bridge_Controller_0001-if00-port0
cargo xtask flash hv3 repeater --serial AA:BB:CC:DD:EE:FF \
  --port /dev/serial/by-id/usb-Silicon_Labs_CP2102_USB_to_UART_Bridge_Controller_0001-if00-port0
```

xtask opens only that port (opening a bridge's port resets the board behind it, so it never lists
or tries others). It must be a CP210x name in `/dev/serial/by-id` that leads to a serial device. The
MAC is checked once the chip answers: a different MAC, flash size (the V3 has 8 MB) or PSRAM stops
the job before anything is read or written, and the board is reset. Many CP2102s report the same USB
serial (`0001`), so with two V3s plugged in, unplug one. Transfers run at 921600 baud. After a
refusal the board is reset into its firmware.

On the V3 the same USB port is the wired link of the running firmware, at 115200 baud: the KISS
modem, the repeater and room-server console, and the companion's USB frames all use it.

**Moving a V3 from ZephCore.** EmberMesh's V3 keeps its bond store and `/lfs` at `0x79C000` and
`0x7A0000`, where ZephCore's V3 keeps them, so a node flashed in place from ZephCore keeps `/lfs`
(identity, prefs, contacts), as a XIAO ESP32-S3 does. These offsets are checked against ZephCore's V3
partition map; the round trip itself has not been run on a V3 yet, so back the node up first.
Flashing a node that runs another firmware needs `--backup <dir>` (see [Flash](#flash)). The V3's
table is not the XIAO ESP32-S3's: xtask refuses a XIAO image on a V3 node and a V3 image on a XIAO
node, backup or not.

The Heltec V3, V4 and V4-R8 are also checked against the chip's eFuse: a V3 has no embedded PSRAM, a
V4 has 2 MB quad PSRAM and a V4-R8 has 8 MB octal PSRAM. Another reading stops the job and names the
board the chip looks like; a reading that fails only warns.

#### Heltec WiFi LoRa 32 V4 and V4-R8

Both boards use the chip's USB-Serial-JTAG port, so they are found by `--serial <MAC>` alone, like the
XIAO. Do not give `--port`.

```sh
cargo xtask build hv4 repeater
cargo xtask flash hv4 repeater --serial AA:BB:CC:DD:EE:FF
```

Without `EM_OTA_PUBKEY` this makes a [dev build](#dev-builds-accept-updates-from-anyone).

- **One V4 image fits the V4.2 and the V4.3.** The node reads its front-end module at boot and drives
  the one it has (GC1109 on the V4.2, KCT8103L on the V4.3). The V4-R8 always has the KCT8103L.
- **Do not mix the V4 and the V4-R8.** Their pin maps differ: the R8's GPIO33 to GPIO37 are its octal
  PSRAM. xtask refuses the other board's image (by its name and by the board marker in a node that
  already runs EmberMesh) and checks the chip's PSRAM eFuse before it writes. If a wrong image does
  get onto a chip, it halts at boot and prints the reason every 5 seconds, on the USB-Serial-JTAG
  port and on the chip's UART at 115200 baud (a V3's USB port shows the UART). Flash the right image.
- **Transmit power.** A new V4 or V4-R8 starts at 10 dBm and `set tx` stops at 22 dBm, about 28 dBm
  out of the front end. Test at low power. See [differences.md](differences.md#boards).

#### LilyGo T-Beam 1W

Tested on hardware as a companion. The other roles (repeater, room server, sensor, KISS modem,
observer and the uplink images), running from a battery and the fan under a long, hot transmission
are not confirmed; please report what you find.

EmberMesh runs the chip's USB-Serial-JTAG port, so a T-Beam 1W that runs EmberMesh is found by
`--serial <MAC>` alone. Do not give `--port`.

```sh
cargo xtask build tbeam1w repeater
cargo xtask flash tbeam1w repeater --serial AA:BB:CC:DD:EE:FF --backup ~/em-backup/tbeam1w
```

Without `EM_OTA_PUBKEY` this makes a [dev build](#dev-builds-accept-updates-from-anyone).

- **The first flash.** Stock MeshCore shows the port under another name, without
  `USB_JTAG_serial_debug_unit`, and does not answer the 1200-baud touch. Hold BOOT, press and
  release RST, then release BOOT: the ROM loader shows the `usb-Espressif_USB_JTAG_serial_debug_unit_<MAC>`
  port. Back the node up from there (`cargo xtask backup tbeam1w <dir> --serial <MAC>`), then flash
  with `--backup <dir>`. If a job leaves the board in the ROM loader, press RST.
- **The final reset.** On this board xtask ends a flash, restore or recover with a watchdog reset
  (`esptool --after watchdog-reset`), after it clears the force-download bit as on every
  USB-Serial-JTAG board. The usual `hard-reset` left the chip in the ROM loader here. The other
  boards keep `hard-reset`.
- **Only the T-Beam 1W's images.** Its images carry a board marker, and xtask refuses another
  board's image on a T-Beam 1W node and a T-Beam 1W image on another board's node (the RAK3112, the
  Heltec V4 and V4-R8 and the T-Deck share its partition table). It also checks the chip's PSRAM
  eFuse: a chip without octal PSRAM is refused.
- **Transmit power.** A new node starts at 10 dBm and `set tx` stops at 22 dBm, about 32 dBm out
  of the PA. Test at low power, with an antenna on. See [differences.md](differences.md#boards).
- **Fan.** The PA fan runs at boot until the first temperature reading, then follows `set fan`
  (see [cli.md](cli.md#power-and-battery)).

#### B&Q Station G2

The G2 uses the chip's USB-Serial-JTAG port, so a G2 that runs EmberMesh is found by
`--serial <MAC>` alone. Do not give `--port`.

```sh
cargo xtask build g2 repeater
cargo xtask flash g2 repeater --serial AA:BB:CC:DD:EE:FF --backup ~/em-backup/g2
```

Without `EM_OTA_PUBKEY` this makes a [dev build](#dev-builds-accept-updates-from-anyone).

Nobody has tested these images on a G2 yet. Back the node up first
(`cargo xtask backup g2 <dir> --serial <MAC>`).

- **Power.** According to resellers, the PA runs only from a 15 V USB-C PD source or a 9 to 19 V
  supply.
- **Antenna.** Always connect an antenna before you power the board.
- **Download mode.** If the board does not enter download mode, hold BOOT, press RESET, then
  release BOOT, and run the command again. If it does not start after a flash, press RESET. These
  are the usual ESP32-S3 steps, untested on a G2.
- **Transmit power.** `set tx` is the SX1262's drive level, not the power at the antenna. A new node
  starts at 7 (about 27 dBm out). `set tx` stops at 19 (about 35 dBm out). Above 19 the PA can burn
  out.
- **Receive gain.** `radio.rxgain` starts off, as the vendor and MeshCore advise. ZephCore starts it
  on.
- **Not used.** There is no battery reading. The screen and the GPS stay off.
- **Power-off.** After `poweroff`, only a reset or a power cycle wakes the board.
- **Moving from ZephCore.** EmberMesh keeps the bond store and `/lfs` where ZephCore's Station G2
  keeps them. This has not been run on a board, so back up first.
- **Only the G2's images.** Its images carry a board marker. The RAK3112, the T-Deck, the Heltec V4
  and V4-R8 and the T-Beam 1W have the same flash size and partition table. An image for one of
  them could drive the G2's PA too hard. Give `g2` as the board name every time.

#### LilyGo T-Beam Supreme

Only the SX1262 version is supported. The LR1121 version is not: do not flash it.

The board uses the chip's USB-Serial-JTAG port, so one that runs EmberMesh is found by
`--serial <MAC>` alone. Do not give `--port`.

```sh
cargo xtask build tbeams3 repeater
cargo xtask flash tbeams3 repeater --serial AA:BB:CC:DD:EE:FF --backup ~/em-backup/tbeams3
```

Without `EM_OTA_PUBKEY` this makes a [dev build](#dev-builds-accept-updates-from-anyone).

Nobody has tested these images on a T-Beam Supreme yet. Back the node up first
(`cargo xtask backup tbeams3 <dir> --serial <MAC>`).

- **Download mode.** If the board does not enter download mode, hold BOOT, press RESET, then
  release BOOT, and run the command again. If it does not start after a flash, press RESET. These
  are the usual ESP32-S3 steps, untested on a T-Beam Supreme.
- **Power chip.** The AXP2101 is set up at boot. The radio and sensor supplies are on, and so is
  the M.2 slot's (DC3, 3.3 V), as with MeshCore and Meshtastic. The GPS, SD card, header and other
  expansion supplies are off. The battery voltage comes from this chip. It charges at 500 mA to
  4.2 V.
- **Not used.** The screen, GPS, SD card and sensors.
- **Power-off.** BOOT wakes the board.
- **The name in an OTA package.** A `.ota` file names this board `tbeam-supreme`, because the full
  name does not fit the package header.
- **No companion WiFi and no uplink images.** The firmware does not use the board's external PSRAM.
- **Only the Supreme's images.** The Heltec V3 has the same flash size, partition table and eFuse
  PSRAM reading. The board marker in the image tells them apart. A node that runs no marked image
  cannot be told from a V3 by these, so give the board name you really have.

### Flash

```sh
cargo xtask build xiaos3 repeater
cargo xtask flash xiaos3 repeater --serial AA:BB:CC:DD:EE:FF
```

**Without `EM_OTA_PUBKEY` this makes a dev build, which accepts updates from anyone in WiFi range
while its update hotspot is open.** Read
[Dev builds accept updates from anyone](#dev-builds-accept-updates-from-anyone) first.

`flash` takes the ELF from `fw-esp/out/` and the partition table from `fw-esp/partitions/`, and
`espflash` writes its own second-stage bootloader. To flash an ELF by path:
`cargo xtask flash xiaos3 --image <elf> --serial <MAC>`. Before it writes, xtask checks that:

- the file is an Xtensa ELF and its name starts with the board's prefix (`xiao_esp32s3_`,
  `rak3112_`, `lilygo_tdeck_`, `heltec_v3_`, `heltec_v4_`, `heltec_v4r8_`, `lilygo_tbeam_1w_`,
  `station_g2_` or `lilygo_tbeam_supreme_`), so an image for another board is refused;
- the partition CSV puts the bond store and `/lfs` where the board's backup layout has them;
- the board is the one `--serial` names (see above);
- the node already runs an image of this layout, or you gave `--backup`;
- on a node of ours, the app it runs is not marked for another board, and its partition table is
  not another board's (a XIAO ESP32-S3 node's table is refused for a Heltec V3 image).

It ends with `flash ok`, and the node restarts into the new firmware.

**The OTA partition layout.** The partition tables in `fw-esp/partitions/` have two app slots,
`ota_0` and `ota_1`, and an `otadata` partition that says which one boots. A USB flash writes the
image into `ota_0`. The first USB flash of a node that has the older, one-slot table installs the
new table and blanks `otadata`; the node's `/lfs` and BLE bonds are not touched. After that the node
can take [OTA updates](ota.md), which write into the slot that is not running.

**The T-Deck's first flash.** A T-Deck as shipped runs LilyGo's Launcher (or another firmware it
started), which keeps its own data where EmberMesh puts the bond store and `/lfs`. Back it up,
then flash with that backup and `--erase-data` (which gives the node a new identity):

```sh
cargo xtask backup lilygo-tdeck --serial AA:BB:CC:DD:EE:FF tdeck-backup
cargo xtask build lilygo-tdeck companion
cargo xtask flash lilygo-tdeck companion --serial AA:BB:CC:DD:EE:FF --erase-data --backup tdeck-backup
```

Without `EM_OTA_PUBKEY` this makes a dev build, which accepts unsigned updates: see
[ota.md](ota.md#dev-builds).

The node then boots with no radio preset and does not transmit until you `set radio` and reboot.
To put the old firmware back, `cargo xtask restore lilygo-tdeck --serial AA:BB:CC:DD:EE:FF
tdeck-backup` writes the backup's whole flash. The display shares the SPI bus with the radio,
so an image for another board must never run on it (the name check above refuses one).

**T-Deck or RAK3112?** The two boards have the same flash size and partition table, so the table
check cannot tell their nodes apart. The T-Deck images name the board in their app descriptor
(project name `embermesh-tdeck-companion`; T-Deck images built before the descriptor carried the
firmware version say `lilygo-tdeck`, and xtask takes either as a T-Deck). On a node of either
board that runs an EmberMesh image, xtask reads the descriptor of the app the bootloader starts
(the slot `otadata` selects, or `ota_0` when `otadata` is blank); an image in the other slot does
not count.

- `flash`: an image for another board onto a node whose app names the T-Deck is refused, with
  or without `--backup`. A T-Deck image onto a node of ours whose app is not marked needs
  `--backup`, a current backup of that node, as for a foreign image.
- `backup` (and the safety backup of `restore --data-only` and `restore --clone-identity`): a node
  whose app names the T-Deck is read only as `lilygo-tdeck`. An unmarked node of ours is read as `lilygo-tdeck` only if its app
  carries the T-Deck's name (`LilyGo T-Deck`, in every T-Deck image), else it is a RAK3112. A node
  with a foreign image is read as the board you name.

#### The T-Deck's microSD card

The T-Deck companion keeps its message history, contacts and channels on a microSD card, if one
is in the slot and you allow it.

- **FAT32 only** (FAT16 also works). exFAT, the format of most cards over 32 GB, is not read: the
  device says the card is not FAT32. Format such a card as FAT32 on a computer (on Windows over
  32 GB this needs a FAT32 tool). The device never formats a card.
- **Put the card in with the power off.** The card is looked for at boot (and every 10 s while
  the slot is empty); a card that stops answering is looked for every 2 s.
- **First use:** the device asks once ("Use this card?"). Only then does it create `EMBER/` (a
  `README.TXT` and one folder per node identity). It never touches other files on the card,
  except `BACKUPS/` at the root.
- **Key loss:** the folder is encrypted with a key that comes from the node's private key. If the
  node is reset (`erase`, `--erase-data`) or gets another identity, the folder can never be read
  again, by anyone. Make backups. A folder from another identity is left alone; the Storage screen
  offers to delete such folders. If the key is changed while the node runs (by the app, or with
  `set prv.key`), the device finishes the open folder, leaves it, and asks about the card for the new
  identity, without a restart. What a key change does:
  - **Contacts that are only on the card stay in the old folder** and are gone from the node. Make a
    backup first. Contacts in the node's own table, and the channels, stay and go into the new folder.
  - Messages from after the change wait (the newest 256 entries) until you allow the new folder. If
    the card is out at the change, the ones from before it that were not saved yet are lost for the
    card. A message that arrives in the very moment of the change can stay on the screen without being
    saved: it may be for either identity.
  - If the card is out at the change, contacts that were only in memory, because they did not fit in
    the node's own table and were not saved yet, are forgotten. They do not come back with the old key.
  - The chats on the screen stay until the next restart; the new folder does not get them.
- **Look at the card:** Storage screen, "Browse files" lists the folders and files with their sizes.
  It only shows them: nothing can be opened, copied or deleted there. The names are the short ones
  (8 characters, a dot and 3), as the device uses them: a file that shows as `UTILIT~1.LUA` has a name
  that is too long. Hidden entries are marked, and only the first 200 entries of a folder are shown.
- **Card almost full:** the device warns at 80% full. When less than 64 MiB is free (on a card under
  640 MiB: less than 10%), it deletes its oldest message history, in 1 MiB pieces. It does this only
  when that frees enough: if your own files fill the card, the history stays.
- **Card full:** if something still does not fit, the oldest piece of the history makes room for it. If
  there is none left to delete, the screen says "Card full" once and the card stays in use. New messages
  show on the screen but may not be saved. Delete files from the card on a computer, or use a larger
  card.

**Backups.** Storage screen, "Back up now" (the node key is included only if you switch "Include
node key" on). The device shows an 8-word passphrase once and asks for words 3 and 7; it is not
stored anywhere, so write it down. The backup is `BACKUPS/BACKUPnn.AGE` at the card root, an
[age](https://age-encryption.org) file. If it does not fit on the card, the screen says "Backup failed"
and "Card full. Nothing was saved."; history is not deleted to make room for a backup. On a computer,
with the card in a reader:

```sh
age -d -o backup.jsonl BACKUP01.AGE     # or: rage -d -o backup.jsonl BACKUP01.AGE
```

Both ask for the passphrase (the words joined with `-`, as shown). `backup.jsonl` has one JSON
object per line: `meta` (node name, public key, firmware), `identity` (only if you included the
node key: its 64-byte private key in hex, the value `set prv.key` takes), then every `contact`,
`channel` (with its secret), `message`, `delivery` and `read` line. A backup with the node key
or with channels holds secrets: keep the decrypted file private.

Data on the card that fails to authenticate (damaged, or changed on a computer) does not stop a
backup. It is left out, and a `damaged` line says what was skipped, where it would have been:

```json
{"type":"damaged","what":"contacts","from":3,"to":4}
{"type":"damaged","what":"messages","segment":7,"from":120,"to":122}
```

`what` is `contacts`, `channels` or `messages`. For contacts and channels, `from` and `to` (not
included) count 472-byte pieces of that list; contacts or channels that lie partly in a skipped
piece are left out. For messages they count journal entries in the journal file numbered
`segment`. The Storage screen also says that some stored data is damaged.

**The transition.** A T-Deck that runs a T-Deck image built before the marker reads as unmarked:
back it up (`cargo xtask backup lilygo-tdeck ...`; its image carries the T-Deck's name), then flash
with `--backup` once. From then on its app is marked. If a gate stops a board you cannot otherwise
flash, `cargo xtask restore <board> --serial <MAC> <backup>` writes a verified backup of that
very node back, whole, and saves the board as it is first ([a wrong image](#a-wrong-image)).

**A node that runs another image needs a backup.** If the node has no EmberMesh partition table, or
its bond store and `/lfs` sit elsewhere, it runs a "foreign" image: stock ZephCore, Arduino
MeshCore, an RNode, or a blank chip. Flashing would put a new layout over its data, so xtask
refuses unless you pass `--backup <dir>`: a verified `cargo xtask backup` of that very node, taken
with the firmware it runs now. xtask checks the backup against the node's MAC and against the
partition table on the chip. It does not compare the firmware or the data, so it cannot tell that a
backup is old. Make a new one right before you flash.

```sh
cargo xtask backup xiaos3 --serial AA:BB:CC:DD:EE:FF ~/em-backup/xiaos3
cargo xtask flash xiaos3 repeater --serial AA:BB:CC:DD:EE:FF --backup ~/em-backup/xiaos3
```

Stock ZephCore keeps its identity, settings and contacts in the same `/lfs` window, so this flash
keeps them, and you do not need `--erase-data`.

**Start with fresh data: `--erase-data`.** `--erase-data` erases the bond store and `/lfs` (the
node gets a new identity and no contacts) and then flashes. It needs `--backup`. Use it when the
old firmware's bytes in those windows do not mount, for example the first install over Arduino
MeshCore on the RAK3112; otherwise the node would run with read-only storage. Before it erases
anything, xtask checks that the bond store and `/lfs` on the node are the same as in the backup. If
they changed since, it stops and asks for a new backup. It erases only these two windows and
nothing else, and reads them back to confirm.

```sh
cargo xtask flash rak3112 repeater --serial AA:BB:CC:DD:EE:FF --backup ~/em-backup/rak3112 --erase-data
```

If the flash fails after the erase, the error says so and names the backup. Put the data back with
`cargo xtask restore <board> --serial <MAC> <dir> --data-only` once the node runs an image of this
layout, or without `--data-only` for the whole flash.

`--backup` and `--erase-data` are for ESP32-S3 boards only, and `--erase-data` without `--backup`
is refused. Do not run `espflash erase-flash` yourself. xtask erases only in `recover` (the whole
flash, after it has checked a backup) and in `--erase-data` (the two data windows).

### Check

Every role talks over the same USB-Serial-JTAG port: the console of a repeater, room server and
sensor, the KISS frames of the modem, and the USB frames of the companion. The companion also runs
BLE. Open the port and press Enter, then type `ver`:

```text
ver
EmberMesh v1.19.0.1 (Build: 7 Dec 2026)
```

- With no program reading the port, the node drops its output. It never blocks.
- A terminal that toggles DTR and RTS when it opens the port resets the chip. To avoid it with
  pyserial, set `dtr = True` and `rts = False` before `open()`.
- A reset by a flashing tool shows as `Unknown` in `get pwrmgt.bootreason`.

A new node does not transmit until you set a radio preset. See [After flashing](#after-flashing).

### The observer image

```sh
cargo xtask build xiaos3 observer
cargo xtask flash xiaos3 observer --serial AA:BB:CC:DD:EE:FF
```

Without `EM_OTA_PUBKEY` this makes a [dev build](#dev-builds-accept-updates-from-anyone).

The same rules apply (a node that runs other firmware needs `--backup`). The observer never
transmits, so the radio-preset steps in [After flashing](#after-flashing) do not apply to it. It
has no BLE and no companion port. After the flash, open the USB console and set up WiFi and the
broker: [observer.md](observer.md#set-it-up). A node that ran a ZephCore observer keeps its WiFi
and broker settings; a repeater keeps its identity.

### Download mode and power-off

- `start dfu` on the console (and `dfu` in the fault console) reboots the chip into the ROM
  download mode. The node replies `OK - rebooting to ESP32 download mode`. It then stays there,
  and does not run the firmware, until you press EN/RESET, power-cycle the board, or run a
  `cargo xtask` flash or reset (xtask clears the flag first). It is the same need for a physical
  reset as the nRF UF2 bootloader has.
- `poweroff` is deep sleep. The XIAO wakes on its user button. The RAK3112 has no button, so it
  needs EN/RESET or a power cycle to wake.
- A repeater, room server or sensor with `powersaving on` sleeps between events once its awake
  window (10 minutes after boot, a button press or typed console input) has run out, and while no
  USB host is on the bus. Flashing and the console are not affected while a host is attached; if
  you plug a cable into a sleeping node and the host fails to see it, replug the cable, press the
  XIAO's button or reset the board ([Light sleep](differences.md#esp32-s3-light-sleep)).

## Encrypted backup files (`backup-seal`, `backup-open`)

The web flasher saves a backup as one encrypted `.embackup` file. `cargo xtask` converts both ways:

```sh
cargo xtask backup-seal <dir> <file.embackup>     # a backup directory to an encrypted file
cargo xtask backup-open <file.embackup> <dir>     # an encrypted file to a directory `restore` reads
```

The passphrase has at least 10 characters (Unicode code points, after NFC normalisation) and is
typed twice to seal, once to open; `--passphrase-stdin` reads one line of standard input instead.
The key is Argon2id (64 MiB, 3 passes, 1 lane) of the passphrase, the file is AES-256-GCM, and
every seal uses a fresh salt and IV. Neither command overwrites a file or writes into a
non-empty directory; the files they write are mode 0600. A wrong passphrase and a changed file
give the same message, and nothing is written. The backup holds private keys: keep the
passphrase apart from the file. Test vectors: `em-backup/vectors/`.

## ESP32-S3 backup, restore and recover

```text
cargo xtask backup  <board> --serial <MAC> [--port <path>] <dir>
cargo xtask restore <board> --serial <MAC> [--port <path>] <dir> [--data-only] [--safety-backup <dir>] [--clone-identity]
cargo xtask recover <board> --serial <MAC> [--port <path>] <dir> [--clone-identity]
```

`<board>` is the name of any ESP32-S3 board in `cargo xtask list`, or its short name, such as
`xiaos3` or `g2`. `--serial` is the MAC, as in [Find the board](#find-the-board). `--port` is for the
[Heltec V3](#heltec-wifi-lora-32-v3-heltec-v3-cp2102-port) only, which needs it. The tools reach the chip through `espflash`, so they work while
the firmware runs, and need no `maint` image. Stop any serial monitor first. `--app`, `--image`,
`--stock-hex` and `--allow-unknown-bootloader` are refused here: they belong to other chips.

### Back up

Run it while the board runs the firmware you want to keep, for example stock ZephCore:

```sh
cargo xtask backup xiaos3 --serial AA:BB:CC:DD:EE:FF ~/em-backup/xiaos3
```

xtask checks the board, reads the whole flash twice, and keeps the data only if the two reads are
identical. A read of the 8 MB XIAO flash takes about 28 seconds, so a backup takes about a minute.
The 16 MB RAK3112 reads twice as much. It writes the files, with `.crc` last, resets the board, and ends with
`backup ok: <dir>`.

| File | What |
|---|---|
| `full.bin` | The whole flash (8 MB on the XIAO, 16 MB on the RAK3112): bootloader, partition table, app and data |
| `bond.bin` | The bond store (16 KiB), cut from `full.bin` |
| `lfs.bin` | The `/lfs` volume (384 KiB): identity, prefs, contacts, channels. Cut from `full.bin` |
| `board.txt` | The board, the chip, and `device=` (the node's MAC, 12 hex digits) |
| `.crc` | SHA-256 and size of each file |

The files are mode 600 and the directory mode 700, because they hold the node's private key. On a
node that ran an observer, `full.bin` and `lfs.bin` also hold the WiFi PSK and the MQTT password,
in plaintext. The
directory must be new or empty, and outside a git work tree or ignored by git. If `git` is not
installed xtask cannot tell, and stops unless `EMBERMESH_ALLOW_NO_GIT=1` is set. Do not commit the
backup.

### Restore

`restore` puts a backup back on the same node:

```sh
cargo xtask restore xiaos3 --serial AA:BB:CC:DD:EE:FF ~/em-backup/xiaos3
```

In order, it:

1. verifies a private copy of the backup (manifest, `board.txt`, and that `full.bin` agrees with
   `bond.bin` and `lfs.bin`). Nothing touches the board before this passes;
2. takes a safety backup of the board as it is now into `<dir>.before-<UTC>` next to the backup, or
   into `--safety-backup <dir>`. If this fails, nothing is changed;
3. writes `full.bin` and reads it back, comparing SHA-256. The image is not sent in one piece:
   long runs of erased flash (`0xFF`) are erased, and the rest is written in chunks of at most
   512 KiB, each printed as `step N of M: written 0x...`. The result is the same image,
   byte for byte, including `otadata` and both app slots;
4. resets the board.

The board then runs the firmware that was in the backup, with its data. This is how you go back to
stock ZephCore (see [migrating-from-zephcore.md](migrating-from-zephcore.md#go-back-to-zephcore)).

`--data-only` writes only `bond.bin` and then `lfs.bin`, and keeps the app that runs now. It checks
the partition table on the chip first and refuses if the node runs a foreign layout, because the
backup's windows would then not be this node's bond store and `/lfs`. It also refuses if that app
is an image for another board. Use a full restore in both cases. The safety backup is taken before
anything is written.

If a write does not read back, `restore` stops and says so. If a step fails (for example
`Timeout while running FlashDeflData`), the error names the step and the address range that may
not be written (`Flash from 0x... to 0x... may not be written`); everything below it is. The flash
now holds a mix of old and new data and the chip stays in its ROM loader: do not reset or unplug
the board. Run the same command again to finish: it writes the whole image again, and takes a new safety backup. The board
as it was is in the first safety backup. (A single write of the whole 16 MB image stopped with that timeout on the RAK3112. The cause is
not confirmed and this fix has not been verified on hardware yet; it likely comes from how
`espflash` times the deflate blocks of the long erased tail, which the chunked restore avoids.)

Restore also stops, with nothing written, when:

- the backup does not verify, has no `board.txt`, names another board, or lacks `full.bin` (or, for
  `--data-only`, `bond.bin` or `lfs.bin`);
- the backup was read from another node. A backup holds one node's identity, so restoring it on a
  different node would give two nodes the same key. Add `--clone-identity` only if you mean that;
- with `--clone-identity` or `--data-only`, the image on the node is for another board
  ([below](#a-wrong-image));
- the backup is of another node and holds an image for another board, as the safety backup of a node
  with a wrong image does. That image would drive the pins of the other node wrongly. Keep the
  backup: it may be the only copy of that node's identity. `--data-only --clone-identity` moves
  only the identity and data;
- with `--data-only`, the backup holds an image for another board that keeps its data elsewhere:
  `bond.bin` and `lfs.bin` may then not be the node's data;
- the safety directory is not empty or is in a git work tree.

#### A wrong image

If an image for another board got onto the node, `backup`, `flash` and `restore --data-only` refuse
it. Put a backup of this very node back whole:

```sh
cargo xtask restore xiaos3 --serial AA:BB:CC:DD:EE:FF ~/em-backup/xiaos3
```

`restore` takes the node's own backup whatever image is on the node, and saves the node as it is
first. If the node has changed since the backup (new contacts, for example), put its newer data back
from that safety backup:

```sh
cargo xtask restore xiaos3 --serial AA:BB:CC:DD:EE:FF ~/em-backup/xiaos3.before-<UTC> --data-only
```

Use `recover` only if `restore` cannot do it: it erases the whole flash and saves nothing of it. If
you have no backup of the node, erase nothing: the node has the only copy of its identity.

### Recover

`recover` is the last way, for a node that `restore` cannot read or write:

```sh
cargo xtask recover xiaos3 --serial AA:BB:CC:DD:EE:FF ~/em-backup/xiaos3
```

It erases the whole flash, writes `full.bin` (in the same steps as `restore`, minus the erases, which the whole-flash erase made redundant), reads all of it back and compares, then resets. It
is the only command that erases the whole flash. For a backup of the same node it takes no safety
backup: what changed on the node since that backup is lost. Use `restore` if the board still
answers. With `--clone-identity`, a backup of
another node is accepted and the board is backed up first, as in `restore`. If the board does not answer, hold
BOOT while you plug it in, then run the command.

### If a command stops

**If a `restore` or `recover` stops while it writes or erases, do not reset or unplug the board.** The
flash holds a mix of old and new data, and xtask leaves the board in its ROM loader on purpose. Run
the same command again to finish.

After most other failures xtask resets the board, and the firmware runs again. If the message says
the board was left in its ROM loader (for example because it is not the board you named), or that
the reset failed, press EN/RESET or unplug it and plug it in again. A read, write or erase that
overruns its time limit is stopped.

## Flashing other firmware (foreign images)

A foreign image is firmware this project did not build, for example a MeshCore or ZephCore
release file. Use `cargo xtask flash --foreign` to try one, with a backup so you can go back. The
command checks the file against the board first, shows a warning, and only then writes. It works
on every board in the table at the top of this page.

```text
cargo xtask flash <board> --foreign <file> --image-for <board> --serial <SERIAL> --backup <dir>
                  [--replace-bootloader]
```

| Option | Meaning |
|---|---|
| `<board>` | The board you are flashing, with no role |
| `--foreign <file>` | The firmware file |
| `--image-for <board>` | The board the file was built for. xtask cannot tell from the file, so you state it. It must be the same board as `<board>`, or nothing is written |
| `--serial <SERIAL>` | Required: the MAC on the ESP32-S3 boards, the board serial on the nRF52840 boards, the probe selector `VID:PID:SERIAL` on the nRF54L15 boards |
| `--backup <dir>` | Required: a current `cargo xtask backup` of this node |
| `--replace-bootloader` | ESP32-S3 only: allow a merged image, which also replaces the bootloader and partition table |

Each of `--foreign`, `--image-for`, `--backup`, `--serial` and `--replace-bootloader` may be given
only once. The command takes no role, `--image`, `--dev` or `--erase-data`.

### Take a backup first

Run `cargo xtask backup` on this node, with the firmware it runs now, right before you flash. See
the backup section for your chip: [nRF52840](#back-up-an-nrf52840-board),
[nRF54L15](#1-back-up) or [ESP32-S3](#back-up). The backup is what lets you go back, and it
holds the node's identity.

xtask checks the backup against the node before it writes, and refuses a backup that does not
match. On the nRF52840 boards it compares only the app with the backup: the bond store and `/lfs`
cannot be read without the `maint` image. A backup taken earlier may then hold stale data, so take
a new one right before each flash.

### Which file to use

Use a file from the MeshCore or ZephCore release page for your exact board. xtask checks the chip
and the layout, not the board model, so a file for another board of the same chip can pass.

| Chip | File | Notes |
|---|---|---|
| ESP32-S3 | The `-merged.bin`, with `--replace-bootloader` | Written from address 0. It replaces the bootloader and partition table |
| ESP32-S3 | The app `.bin` | Only when the node already runs a non-EmberMesh partition table, for example stock MeshCore. It goes into the app slot of the node's own table. On a node with EmberMesh's table, or no valid table, it is refused (`E_ESP_NODE_TABLE`): use the `-merged.bin` |
| nRF52840 | The `.uf2` | Never the DFU `.zip`; it is refused (`E_DFU_ZIP`). The file must lie in the app area of the board |
| nRF54L15 | Intel HEX (`.hex`), ELF, or a raw `.bin` | For example a ZephCore `.hex`. It must lie below the bond store |

Examples checked on hardware: on a RAK3112, MeshCore 1.19.0
`RAK_3112_repeater-*.bin` (the app alone, over the node's stock table) and
`RAK_3112_companion_radio_usb-*-merged.bin`; on a XIAO nRF54L15, ZephCore
`xiao_nrf54l15-nrf54l15-cpuapp-repeater-*.hex`. The nRF52840 path has been tested in the simulator
only, not on a board.

```sh
# RAK3112, app only (the node runs stock MeshCore)
cargo xtask backup rak3112 --serial AA:BB:CC:DD:EE:FF ~/em-backup/rak3112
cargo xtask flash rak3112 --foreign ~/Downloads/RAK_3112_repeater-v1.19.0-a292187.bin \
  --image-for rak3112 --serial AA:BB:CC:DD:EE:FF --backup ~/em-backup/rak3112

# RAK3112, merged image
cargo xtask flash rak3112 --foreign ~/Downloads/RAK_3112_companion_radio_usb-v1.19.0-a292187-merged.bin \
  --image-for rak3112 --serial AA:BB:CC:DD:EE:FF --backup ~/em-backup/rak3112 --replace-bootloader

# XIAO nRF54L15 (the serial is the probe selector from `probe-rs list`)
cargo xtask flash xiao54 --foreign ~/Downloads/xiao_nrf54l15-nrf54l15-cpuapp-repeater-c6e4958.hex \
  --image-for xiao54 --serial 2886:0066:ABC12345 --backup ~/em-backup/xiao54
```

These are MeshCore 1.19.0 and ZephCore 1.18.3 release files; these three runs were tested on
hardware and then undone with `cargo xtask restore`. Use the names of the files you downloaded.

### What the warning says

After the checks pass and before the first write, the command prints a warning on standard error.
It has this shape (the details differ by chip):

```text
FOREIGN IMAGE <file> (<format>, <n> bytes, sha256 <first 16 digits>)
  board <board> (<chip>), node <MAC> | probe <probe> | node <serial>
  writes <address range> <what>
  This replaces EmberMesh. The other firmware may erase, reformat or misread the node's
  identity, settings, contacts and BLE bonds. They are in the backup <dir>.
  W_IDENTITY_AT_RISK: ...
  (more warnings, each with its code)
  To go back: cargo xtask restore <board> --serial <SERIAL> <dir>
```

On the nRF52840 boards it adds a line saying that only the app was compared with the backup, so
take the backup right before flashing. Read the address ranges and the sha256 before you let the
write go on. The last line is the command that puts the node back.

### Refusals and warnings

A refusal (`E_*`) stops the command with nothing written. A warning (`W_*`) is printed and the
write goes on. Do not look for a way around a refusal; get the right file instead.

| Code | Meaning |
|---|---|
| `E_EMPTY` | The file has no bytes |
| `E_FORMAT_UNKNOWN` | The content is none of UF2, an ESP-IDF image, Intel HEX, ELF or a raw Cortex-M binary. xtask reads the content, not the file name |
| `E_TOO_BIG` | The file is larger than the flash, or than 48 MiB |
| `E_WRONG_CHIP` | The file is for another chip, for example a UF2 on an ESP32-S3 |
| `E_WRONG_FORMAT` | Right chip, wrong kind of file for it, for example a `.hex` on an nRF52840, which takes a `.uf2` |
| `E_DFU_ZIP` | A DFU `.zip` package. Use the `.uf2` of the same release |
| `E_ESP_CHIP_ID` | The ESP image header is not for an ESP32-S3 |
| `E_ESP_FLASH_SIZE` | The image asks for more flash than the board has |
| `E_ESP_TABLE` | The partition table of a merged image is invalid, or its app slot holds no ESP32-S3 app |
| `E_ESP_IMAGE_CORRUPT` | An ESP image whose segments, checksum or SHA-256 do not fit: a cut-off download or a damaged file |
| `E_ESP_APP_HEADER` | An ESP image that is neither a merged image nor an app |
| `E_ESP_SECURE_BOOT` | The app of a merged image carries a secure-boot signature block. EmberMesh's releases are not signed, so the layout of the web flasher refuses it instead of cutting the signature off |
| `E_ESP_NODE_TABLE` | An app `.bin`, but the node's partition table is missing, invalid or EmberMesh's own, so there is no slot for it. Use the `-merged.bin` |
| `E_ESP_APP_SLOT_SIZE` | The app is larger than its slot |
| `E_ESP_OTHER_BOARD` | The node runs an EmberMesh image marked for another board (its app descriptor names that board, for example `embermesh-tdeck-companion`) that shares this board's partition table. An image for this board would drive the other board's pins. Flash the other board's image, or use that board's name. Refused with or without a backup |
| `E_UF2_MALFORMED` | A bad UF2 file (magic, block size, alignment, numbering or duplicate blocks) |
| `E_UF2_FAMILY` | A UF2 block that is not for the nRF52840 |
| `E_UF2_BASE` | The lowest address is not the board's app base. The file is for another bootloader layout or board |
| `E_UF2_RANGE` | Data at or above the end of the app area (`0xD0000`) |
| `E_HEX_MALFORMED` | An Intel HEX file that does not parse |
| `E_ELF_MALFORMED` | An ELF file that is not a well-formed 32-bit little-endian image with loadable data |
| `E_NRF54_RANGE` | Data outside the nRF54L15 app area, `0x0` to `0x14A000` |
| `W_IDENTITY_AT_RISK` | Always given. The other firmware may erase, reformat or misread the data in EmberMesh's windows |
| `W_OVERWRITES_DATA` | The write covers one of EmberMesh's data windows (the bond store or `/lfs`) |
| `W_ESP_FLASH_SMALLER` | The ESP image header names less flash than the board has |
| `W_REPLACES_BOOTLOADER` | A merged image replaces the bootloader and partition table |
| `W_DATA_UNDER_PARTITION` | A partition of the new table covers an EmberMesh data window, so the other firmware may write there later |
| `W_BOARD_NOT_IN_IMAGE` | The file does not say which board it was built for. This is why `--image-for` is required |

Two more stops are not codes. A merged image without `--replace-bootloader` stops with a message
that asks for it. `--image-for` naming another board than `<board>` stops with both names.

### Go back

`cargo xtask restore` puts the backup back, with the firmware and data you had. The warning's last
line gives the exact command:

```sh
cargo xtask restore rak3112 --serial AA:BB:CC:DD:EE:FF ~/em-backup/rak3112
```

Both the RAK3112 and the XIAO nRF54L15 examples above were restored this way on hardware. For the
chip-specific restore steps and options see the backup sections above.

### Same rules in a crate

The checks live in the `em-flashrules` crate, not in xtask. It does no I/O, is `no_std`, and builds
for WebAssembly, so the web flasher can apply the same rules.

## After flashing

A node that has no radio preset does not transmit. The build default (869.618 MHz) is wrong for
much of the world, so you must choose your region's preset. Receiving stays on.

1. Set the preset. The arguments are frequency (MHz), bandwidth (kHz), spreading factor and coding
   rate, separated by commas:

   ```text
   set radio <freq>,<bw>,<sf>,<cr>
   OK - reboot to apply (CAD reset)
   ```

   Use the values your local mesh uses. The companion app's radio settings do the same thing.
2. Reboot the node: `reboot`.
3. Check:

   ```text
   get radio.active
   ```

   The reply shows the preset the radio runs now, then `tx_enabled=1 (open)`. If you see
   `tx_enabled=0`, either no preset is set (`not configured`) or a change is waiting for a reboot
   (`pending reboot`).

A node upgraded in place from ZephCore keeps its saved preset and transmits at once. A KISS modem
stores no preset, so the host must send `SET_RADIO` after every boot.

Set a real admin password too (`password <new>`, up to 15 characters). The default is a known
value and the console warns about it at every boot.

The default BLE PIN is 123456. Change it from the app if the node is in a place others can reach.

Next: [cli.md](cli.md) for every command, or [Set up a node](guides/setup.md) for the whole path
from a new board to the phone app.
