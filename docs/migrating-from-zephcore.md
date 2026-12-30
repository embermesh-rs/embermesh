# Migrating from ZephCore

Move a node from ZephCore (Zephyr) to EmberMesh without losing its identity, contacts or settings,
and go back if you need to. EmberMesh reads ZephCore's files where they are, so there is no export
and import step.

This page is for a node that runs ZephCore now, on a board listed in
[flashing.md](flashing.md). Upgrading from Arduino MeshCore is not covered.

## What carries over

EmberMesh opens the node's `/lfs` volume read-only on first boot, checks it, and keeps using the
same files in place.

| Carried | Notes |
|---|---|
| Identity (`_main.id`) | Same public key, so your contacts still know the node |
| Settings (`prefs.json`) | Same format. The older `new_prefs` and `repeater/prefs` files are read only if `prefs.json` is unusable, and are never rewritten |
| Contacts (`contacts3`), channels (`channels2`) | On the XIAO nRF52840 these live on the external QSPI flash (`/ext`); EmberMesh uses it the same way. A single `contacts3` from ZephCore 1.19.0 or older becomes chunk files (`/contacts3.000` and up, as in ZephCore 1.19.1) on the first boot; ZephCore 1.19.1's own chunks are used as they are (see [Go back to ZephCore](#go-back-to-zephcore)) |
| Each contact's last advert (`adv_blobs`) | Needed to share or export a contact |
| Repeater, room server and sensor files (`repeater/*`) | Including the access list (`acl`) and regions |
| The radio preset | A saved preset counts as configured, so an upgraded node keeps transmitting at once. An [invalid one](differences.md#invalid-saved-radio-settings) keeps transmit off |

A repeater, room server and sensor share one identity and one set of files, as in ZephCore.
Reflashing a board from one of these roles to another keeps its identity, settings and access list.
The KISS modem is different: it has its own identity (`/kiss/_main.id`), so a ZephCore KISS modem
shows a new public key to its host after the upgrade.

## What does not carry over

- **BLE bonds.** Your phone must pair again. See [Re-pair the phone](#re-pair-the-phone).
- **Features EmberMesh does not have.** See [differences.md](differences.md#not-available). Check
  the list before you move a board that uses companion WiFi or OTA. A ZephCore observer can move in
  place to the EmberMesh [observer](observer.md#move-to-or-from-an-observer).

**ESP32-S3 boards.** EmberMesh keeps its data where ZephCore does on the XIAO ESP32-S3 (`xiaos3`),
Heltec V3 (`hv3`), V4 (`hv4`) and V4-R8 (`hv4r8`), and B&Q Station G2 (`g2`). Only the XIAO's upgrade
has been tested on hardware. For another ESP32-S3 board, read [flashing.md](flashing.md) first.

## Before you upgrade

1. **Back up.** Nothing here is meant to lose data, but it is a firmware swap.
   - XIAO nRF54L15: run `cargo xtask backup xiao54 <dir>` (or `tools/nrf54-backup.sh`). See [flashing.md](flashing.md#1-back-up).
   - nRF52840 boards: back up the
     node while it still runs ZephCore (this builds the `maint` tool image if you have none). `<board>` is
     its name in `cargo xtask list`, and `<SERIAL>` is in the board's `/dev/serial/by-id/` name (see
     [flashing.md](flashing.md#the-quick-way-cargo-xtask-flash)). **`rak` is the RAK3401. A RAK4631 is
     `rak4631`.** Their stock bootloader looks the same, so xtask cannot catch a mix-up:

     ```sh
     cargo xtask backup <board> --serial <SERIAL> ~/em-backup/<board>
     ```

     The backup holds the ZephCore app, the identity, settings, bonds and
     contacts. It is bound to this node. See
     [flashing.md](flashing.md#nrf52840-backup-restore-and-recover) for the details.
     It also helps to export your contacts from the app and to save the node's private key
     (`get prv.key` on the USB console). Store the key offline and do not share it.
   - ESP32-S3 boards: no extra image is needed. Find the board's MAC in its
     `/dev/serial/by-id/` name (`usb-Espressif_USB_JTAG_serial_debug_unit_<MAC>-if00`). Stock
     ZephCore on the XIAO companion uses the native USB port, so the board may not show that
     name: hold the BOOT button while you plug it in. The Heltec V3's name has no MAC, and every
     command for it also needs `--port` (see
     [Heltec V3](flashing.md#heltec-wifi-lora-32-v3-heltec-v3-cp2102-port)). Then back up while the
     board still runs ZephCore:

     ```sh
     cargo xtask backup <board> --serial <MAC> ~/em-backup/<board>
     ```

     The backup is the whole flash. On the XIAO (8 MB) it takes about a minute. It is bound to this node's MAC.
     Details: [flashing.md](flashing.md#esp32-s3-backup-restore-and-recover).
2. **Set a real admin password** on every repeater, room server and sensor. ZephCore accepts an
   empty password. EmberMesh refuses it, and a node with the default password prints a warning at
   every boot.
3. **Check the clock of whoever administers the node.** EmberMesh refuses remote admin commands
   from a client whose clock is more than an hour behind the node's, and refuses a repeated or
   older timestamp. Sync the admin's clock first.
4. **Have a radio preset in mind** if the node's saved preset is not what you want. An upgraded
   node keeps it.

## Upgrade

Follow [flashing.md](flashing.md) for your board. In short:

- **nRF52840 boards:** back up, then run `cargo xtask flash <board> <role> --serial <SERIAL>` (or
  enter the UF2 bootloader and copy the EmberMesh `.uf2` by hand). Do not erase the chip.
- **XIAO nRF54L15:** back up, then run `cargo xtask flash xiao54 <role>` (or `tools/nrf54-flash.sh` on the `.elf`). EmberMesh reuses
  ZephCore's `/lfs` at the same address and leaves ZephCore's BLE settings file untouched.
- **ESP32-S3 boards:** back up, then build and flash in place. ZephCore's flash has no EmberMesh
  partition table, so xtask needs the backup you just made. Without `EM_OTA_PUBKEY` this makes a dev
  build: read [Dev builds accept updates from anyone](flashing.md#dev-builds-accept-updates-from-anyone)
  first.

  ```sh
  cargo xtask build <board> companion
  cargo xtask flash <board> companion --serial <MAC> --backup ~/em-backup/<board>
  ```

  The backup resets the board into ZephCore. If you had to hold BOOT for the backup, do it again
  before the flash. Do not add `--erase-data`: it would erase the identity and contacts you want to keep. After the
  flash the board uses the USB-Serial-JTAG port, with a new name (the Heltec V3 keeps its port); see
  [differences.md](differences.md#boards). The identity, settings (`prefs.json`) and contacts in
  `/lfs` carry over. The BLE bonds do not, so pair the phone again.

Then:

1. Open the console and run `ver`. It reads `EmberMesh v<MeshCore base>.<revision> (Build: <date>)`.
2. Run `get public.key` and compare it with the key the node had under ZephCore. A different key
   means EmberMesh did not use your old volume. See [If the node has a new identity](#if-the-node-has-a-new-identity).
3. Run `get radio` and `get radio.active`. After an upgrade both show your old preset, and
   `tx_enabled=1`.

### Re-pair the phone

EmberMesh stores bonds in its own area and does not read ZephCore's. After the upgrade:

1. On the phone, remove ("forget") the old node in the system Bluetooth settings.
2. In the MeshCore app, connect to the node again and enter the PIN. The default is `123456`.
   Companion data needs an authenticated link, so a phone that is not bonded gets no data.

EmberMesh pairs with LESC only. A host that cannot do LESC, such as some Windows machines, will not
pair. ZephCore also offers a legacy method for those.

After a failed pairing the phone cannot find the node for 30 seconds, and for 60 seconds after each
further failure. You then also have 15 seconds to type the PIN instead of 60. Both go back to normal
once a pairing succeeds.

### What else changes

- **Transmit guard.** A node with no saved preset (a new or factory-reset one) does not transmit
  until you set one. An upgraded node already has one. See [flashing.md](flashing.md#after-flashing).
- **Remote CLI.** A command sent over the mesh with timestamp 0 is treated as remote, not local.
  See [cli.md](cli.md#local-and-remote).
- **Factory reset.** `erase` also erases the BLE bonds.
- **Watchdog.** A 30-second hardware watchdog restarts a hung node. After two failed boots in a row
  the node stays in a fault console (`reboot`, `dfu`, `erase`) instead of boot-looping.
- **Release panics print nothing.** Read the cause with `get pwrmgt.bootreason`.
- **USB names.** The USB product strings read "EmberMesh ...", so host tools see new names.

## If the node has a new identity

EmberMesh never formats a volume that holds data. If it cannot mount the old `/lfs`, it leaves the
volume alone, runs with a temporary identity kept in RAM, discards saves with a warning, and waits.
So a new public key after the upgrade usually means a volume it could not read, not that your old
data is gone.

- Do not run `erase`. It formats the volume.
- Reflash ZephCore (see below) to check that the old data still reads there.
- If the volume is damaged, restore your backup.

A damaged `_main.id` is copied to `<path>.bad` and reported. It is never silently replaced.

## Go back to ZephCore

EmberMesh keeps ZephCore's on-disk format, including the filesystem's own version (2.1), so
ZephCore can read the volume again.

- **nRF52840 boards.** With a backup of stock ZephCore, one command puts back its app, identity,
  settings, bonds and contacts:

  ```sh
  cargo xtask restore <board> --serial <SERIAL> ~/em-backup/<board>
  ```

  The app is the backup's `app.bin` (the default, the same as `--app backup`). Before it writes
  anything, the command saves the board as it is now, with your changes made under EmberMesh, into
  `~/em-backup/<board>.before-<UTC>`. The node returns to the state of the backup. If the board
  does not start, double-tap reset to open the UF2 drive and use `cargo xtask recover` with the
  same arguments instead.

  To put a ZephCore UF2 you downloaded on the board, name it with `--image`:

  ```sh
  cargo xtask restore <board> --serial <SERIAL> ~/em-backup/<board> --image ~/zephcore-<board>.uf2
  ```

  `--image` with a stock ZephCore UF2 has not been tested on hardware. With no backup at all, you
  can still copy ZephCore's `.uf2` to the UF2 drive by hand and not erase the chip. Checked this
  way on the XIAO nRF52840 companion: ZephCore read the volume back with the same identity and its
  contacts. The other boards and roles share the same code but have not all been checked, so back
  up first.
- **XIAO nRF54L15.** One restore erases the chip and puts back
  your backup of stock ZephCore:

  ```sh
  cargo xtask recover xiao54 ~/em-backup/xiao54 --stock-hex
  # fallback: cd fw-nrf && bash --noprofile --norc tools/nrf54-recover.sh --backup ~/em-backup/xiao54 --stock-hex
  ```

  `recover` needs `stock.hex` listed in the backup (see [flashing.md](flashing.md#1-back-up)). This
  returns the node to the state of the backup, so changes you made under EmberMesh are lost.
  Flashing ZephCore's hex over EmberMesh without erasing, to keep the changes, has not been tested.

  The other way back, without an erase: `cargo xtask restore xiao54 ~/em-backup/xiao54` puts the backup's raw `full.bin`
  back, which is enough when the backup was taken from stock ZephCore. It was checked on the XIAO
  nRF54L15: a backup taken after the restore matched the first one byte for byte.
- **ESP32-S3 boards.** With a backup of stock ZephCore, one command puts back the whole flash: its
  bootloader, app, identity, settings, contacts and bond store. For a board other than the XIAO, use
  its name in place of `xiaos3`.

  ```sh
  cargo xtask restore xiaos3 --serial <MAC> ~/em-backup/xiaos3
  ```

  Before it writes anything, the command saves the board as it is now, with your changes made
  under EmberMesh, into `~/em-backup/xiaos3.before-<UTC>`. Then it writes `full.bin`, reads it
  back to compare, and resets the board. The node returns to the state of the backup, and changes
  you made under EmberMesh are lost (they stay in the safety backup). If the board does not start,
  `cargo xtask recover xiaos3 --serial <MAC> ~/em-backup/xiaos3` erases the whole flash and writes
  the backup again. If the board does not answer, hold BOOT while you plug it in first.

  The round trip was tested on a XIAO ESP32-S3 companion: ZephCore 1.17.6, then EmberMesh, then
  ZephCore again, with the same identity key throughout. It has not been tested on the other
  ESP32-S3 boards.

After the downgrade:

- Pair the phone again. Forget the node on the phone first. On the XIAO ESP32-S3 the BLE address
  differs between the two firmwares anyway (see [differences.md](differences.md#boards)).
- **Contacts.** ZephCore 1.19.1 reads the chunk files (`/contacts3.000` and up) EmberMesh writes,
  so the whole list comes back. ZephCore 1.19.0 and older read only a single `/contacts3` and
  start with an empty contact list; the chunks stay on flash. If you then upgrade to EmberMesh
  again, the contacts ZephCore saved meanwhile replace the chunks (as they do for ZephCore
  1.19.1 itself).
- **ZephCore 1.19.2 holds fewer contacts.** Its companions store at most 250 on most boards
  (nRF54L boards keep their higher limits, and small boards their lower ones). If there are more, it
  keeps the favourites and the most recently changed contacts on the first boot and drops the rest.
  Before you go back, export the ones you must keep in the app: restoring a backup puts back the
  contact list of the backup, and favourites you marked since then are lost with the rest. If you
  only install ZephCore over EmberMesh, without restoring a backup, marking them as favourites is
  enough.
- **The repeater's request filter starts empty on ZephCore 1.19.2.** Its table has a new file
  version, so it does not read the one EmberMesh (or ZephCore 1.19.1) wrote, and learns the pairs
  again.
- The BLE bonds ZephCore stored are untouched on the nRF54L15. On the nRF52840, EmberMesh uses its
  own bond area at `0xD0000`; whether ZephCore's old bonds still work after a round trip has not
  been checked on hardware, so expect to pair again.
- Anything EmberMesh adds beside ZephCore's files (for example the transmit-guard marker, the
  replay-protection files `repeater/acl_ts`, `repeater/acl_mk` and `repeater/acl_sh`, `/kiss/_main.id`, and, in development builds, the contact overflow files `/contacts3.1` to `/contacts3.48`) is
  ignored by ZephCore.
- Do not switch between ZephCore and an Arduino-core firmware (MeshCore for Arduino, Meshtastic)
  without erasing in both directions. That is true of ZephCore itself, not only EmberMesh.

## Settings that moved or changed

| ZephCore | EmberMesh |
|---|---|
| Version `1.18.3-zephcore` | `EmberMesh v<MeshCore base>.<revision>` (now v1.19.0.1) |
| Transmits on the build default preset | No transmit until a preset is set |
| Empty admin password allowed | Refused |
| `set tx` clamped later by the radio | `set tx` refuses a value above the board's ceiling |
| Remote CLI with timestamp 0 runs as local | Runs as remote |
| Companion contact name or position saved within 5 s | Saved within 1 hour, or at any halt |
| Factory reset leaves bonds | Factory reset erases bonds |
| Formats `/lfs` after a failed mount | Formats only a completely blank region, or on `erase` |

The full list is [differences.md](differences.md).
