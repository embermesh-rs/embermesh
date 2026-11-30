# Flashing

How to put an EmberMesh image on each supported board. You need the image files first: build them
with [building.md](building.md), or use a prebuilt set.

| Board | Chip | How you flash | Section |
|---|---|---|---|
| Seeed XIAO nRF52840 | nRF52840 | UF2 drive | [nRF52840 boards](#nrf52840-boards-uf2) |
| Heltec Mesh Node T1 | nRF52840 | UF2 drive | [nRF52840 boards](#nrf52840-boards-uf2) |
| RAK3401 + RAK13302 1 W | nRF52840 | UF2 drive (serial DFU if the factory app is still on) | [RAK3401](#rak3401-with-the-factory-app) |
| LilyGo T-Echo | nRF52840 | UF2 drive | [nRF52840 boards](#nrf52840-boards-uf2) |
| Seeed XIAO nRF54L15 | nRF54L15 | SWD with the tools in `fw-nrf/tools/` | [nRF54L15](#xiao-nrf54l15-swd) |
| RAK3312 (ESP32-S3) | ESP32-S3 | not available yet | [ESP32-S3](#esp32-s3-rak3312) |

## Before you start

- Pick the image that matches your board and the role you want. Roles: `companion` (phone app over
  BLE or USB), `repeater`, `room_server`, `sensor`, `kiss` (KISS modem on the USB serial port). The
  RAK3401 has only `companion` and `repeater`.
- Do not erase the whole chip. The firmware keeps its identity, settings, contacts and BLE bonds in
  flash outside the app area, and a UF2 flash leaves them alone. A whole-chip erase loses them.
- Coming from ZephCore? Read [migrating-from-zephcore.md](migrating-from-zephcore.md) first.
- A new node does not transmit until you set a radio preset. See
  [After flashing](#after-flashing).

## nRF52840 boards (UF2)

These boards have a UF2 bootloader. It shows a USB drive; copying a `.uf2` file to the drive
writes the app and reboots.

Each image is built for one bootloader layout: the XIAO uses base `0x27000`, the others
`0x26000`. Only flash the image named for your board. Image names are in
[building.md](building.md#build-the-images).

### The quick way: `cargo xtask flash`

On Linux, `cargo xtask flash` does steps 1 and 2 below for you:

```sh
cargo xtask build xiao repeater
ls /dev/serial/by-id/                      # the board's serial is in the name, after the last "_"
cargo xtask flash xiao repeater --serial <SERIAL>
```

`--serial` is required, and the command never picks a board for you: the board type cannot be read
from USB, and several boards share one flash base, so an image for the wrong board would pass every
check. Without `--serial` it lists the attached serials and stops. The serial is the one in the
board's `/dev/serial/by-id/usb-EmberMesh_*_<SERIAL>-if00` name (or in its UF2 drive name,
`/dev/disk/by-id/usb-Adafruit_nRF_UF2_<SERIAL>-0:0`, if it is already in the bootloader).

It checks the UF2 file, does the 1200-baud touch if needed, waits for the drive, confirms the drive
reports the same serial, mounts it with `udisksctl` if needed (it needs `lsblk`, `stty` and
`udisksctl`), copies the file and waits for the board to restart. If no EmberMesh USB port comes
back within 30 seconds it only warns, since bring-up images may not enumerate. It needs the `.uf2`
in `fw-nrf/out/` first. For the nRF54L15 the same command runs `elf-guard.py` and
`tools/nrf54-flash.sh` (see [XIAO nRF54L15](#xiao-nrf54l15-swd)); back up first.

To do it by hand, follow the steps below.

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
EmberMesh v1.18.0.1 (Build: 27 Nov 2026)
```

A companion talks the companion protocol on the port and in BLE. A KISS image speaks raw KISS
frames, with no text and no echo.

If the console shows nothing, send an empty line first: the first line sent after the port opens
can be dropped.

## nRF52840 backup, restore and recover

These boards have no probe. `cargo xtask backup | restore | recover <board> --serial <SERIAL> <dir>`
use the UF2 bootloader and a small `maint` tool image (build it first: `cargo xtask build <board>
maint`; `build all` also builds it). `--serial` is required: the board is never guessed.

- **backup** flashes `maint` in place of the app, reads `/lfs`, the bond store and (XIAO, T-Echo)
  `/ext` twice and compares them with the device's SHA-256, writes the manifest last, and flashes
  the app back from the bootloader's `CURRENT.UF2` (kept as `app.bin`). `board.txt` records the
  board, the node (`device=`, the 16-digit USB serial) and what the bootloader said it was.
- **restore** verifies a private copy of the backup first, takes a safety backup of the board as it
  is into `<dir>.before-<UTC>` (or `--safety-backup`; it stops if that fails), writes only the
  sectors that differ (`/ext`, bonds, then `/lfs`), compares SHA-256, and puts the app on:
  `--app backup` (the default), `--app none` (stay in the bootloader), `--app <role>`,
  `--image <file>` (a UF2 for this board), or `--data-only` (keep the app that was on the board).
- **recover** is restore, starting from a drive you opened by double-tapping reset. Neither erases
  the whole chip.
- A backup holds one node's identity. Restoring it on another node is refused unless you give
  `--clone-identity`, which leaves two nodes with the same key. A bootloader whose Board-ID this
  tool does not know is refused unless you give `--allow-unknown-bootloader`.
- If a run stops after `maint` was flashed, the board is left on `maint`; run the same command
  again. After that, `--data-only` has no app of its own to put back and ends with an error: name
  `--app backup` or `--image`.
- **What this does not protect against:** a hostile or modified board can report any USB serial and
  Board-ID, and the host cannot tell. The checks (serial, Board-ID, `board.txt`, INFO against the
  layout) catch mistakes, not an attacker with the board in hand.

## RAK3401 with the factory app

A RAK3401 may arrive running its factory Arduino app. After a 1200-baud touch its bootloader can
show no UF2 drive. In that case flash over serial DFU instead:

1. Build a DFU package from the image with `adafruit-nrfutil dfu genpkg`, using SoftDevice
   requirement `--sd-req 0xB6`.
2. Flash it with `adafruit-nrfutil dfu serial` on the board's serial port.

Once EmberMesh is running, later updates use the normal UF2 drive.

The RAK3401 needs UICR `NFCPINS` set so that P0.09 and P0.10 work as GPIO. The firmware sets it
once on first boot if needed, without an erase, which costs one extra reset.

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
selector). They never write UICR and never use whole-chip erase, except `recover`,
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
| `board.txt` | The board and chip the backup was made for. Restore and recover refuse a backup for another board; a backup without it is accepted as a legacy `xiao54` backup. The scripts `nrf54-backup.sh` and `nrf54-recover.sh` write none and check one if it is present |
| `.crc` | SHA-256 and size of each file; the recover tool refuses a backup without it |

These files contain the node's private key and BLE keys. The tool makes the files mode 600 and the
directory mode 700. Keep them private and do not commit them.

If you want to be able to go back to stock ZephCore, also put ZephCore's `zephyr.hex` for this
board in the backup directory as `stock.hex`, then list it in the manifest:

```sh
python3 -I tools/words2bin.py --make-manifest ~/em-backup/xiao54 lfs.bin bond.bin full.bin board.txt stock.hex
```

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

`--serial` is the optional probe selector `VID:PID:SERIAL` (for the script, `NRF54_PROBE`); neither backs up for you.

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
`NRF54_ATTACH_WAIT_S`, default 60 seconds). There is no script for it.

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

## ESP32-S3 (RAK3312)

Not available yet. Hardware bring-up passed on the RAK3312, but the firmware and its build are not
done. There are no images and no flashing steps to follow.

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

Next: [cli.md](cli.md) for every command.
