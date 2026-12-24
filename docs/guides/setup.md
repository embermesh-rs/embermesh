# Set up a node

This guide takes a new node from a bare board to one that sends and receives on your mesh. It
covers choosing a board and role, backing up, flashing, setting the radio, connecting the phone
app, and the first advert. Each step links to the page that has the details.

You need a supported board, a USB cable and a computer. For the phone app you need the MeshCore
app on your phone.

## 1. Pick a board and a role

The roles:

| Role | What it does | Typical use |
|---|---|---|
| `companion` | Talks to the MeshCore phone app over BLE or USB | Your handheld node |
| `repeater` | Forwards packets and extends the mesh | A node on a roof or hill |
| `room_server` | Keeps posts that logged-in users read later | A shared message board |
| `sensor` | Answers telemetry requests | A remote reading |
| `kiss` | A KISS modem on the USB serial port | Use with host software |

Role names in `cargo xtask` use a hyphen: `room-server`. On the ESP32-S3 boards there are more
images (observer, uplink and bridge repeaters). See [observer.md](../observer.md) and
[bridges.md](../bridges.md).

Pick a board from the table in the [README](../../README.md#supported-boards). Not every board has
every role: the RAK3401 has only `companion` and `repeater`. Boards marked development and test
only (the AB Labs LR2021 carrier) are built but not released. Do not
use them for a node you rely on.

To see every image that exists:

```sh
cargo xtask list
```

## 2. Back up

If the board runs other firmware (ZephCore, MeshCore, a factory app), back it up first. The backup
holds the node's identity, settings and contacts, and it is the only way back. A new, blank board
needs no backup.

Backups hold private keys. Keep them out of git and out of shared folders.

- nRF52840 boards: `cargo xtask backup <board> --serial <SERIAL> <dir>`. See
  [flashing.md](../flashing.md#nrf52840-backup-restore-and-recover).
- XIAO nRF54L15: [flashing.md](../flashing.md#1-back-up).
- ESP32-S3 boards: `cargo xtask backup <board> --serial <MAC> <dir>`. See
  [flashing.md](../flashing.md#esp32-s3-backup-restore-and-recover).
- The web flasher can also take a backup (next step).

Coming from ZephCore? Read [migrating-from-zephcore.md](../migrating-from-zephcore.md) first. An
in-place upgrade keeps the identity and contacts, but the phone must pair again.

Do not erase the whole chip on an nRF52840 board. The firmware keeps its data outside the app
area, and an erase loses it.

## 3. Flash

Choose one way.

### The web flasher

Open <https://flasher.embermesh.dev/> in desktop Chrome or Edge, pick your board and role, and
follow the page. It needs no tools. If your board or role is not in its list, use `cargo xtask`. See
[flashing.md](../flashing.md#web-flasher).

### `cargo xtask`

This builds from source. You need the toolchains in [building.md](../building.md) and the
`ember-meshcore` repository checked out next to this one. Build, find the board's serial, flash:

```sh
cargo xtask build xiao companion
ls /dev/serial/by-id/
cargo xtask flash xiao companion --serial <SERIAL>
```

- `<SERIAL>` is the board's USB serial from `/dev/serial/by-id/`. On the ESP32-S3 boards it is the
  board's MAC address. The command never guesses the board: several boards share one flash base,
  and an image for the wrong board passes every check. Use the board name you really have.
- The XIAO nRF54L15 is flashed over SWD with a probe, after a backup. See
  [flashing.md](../flashing.md#xiao-nrf54l15-swd).
- A board that runs other firmware needs `--backup <dir>` on the ESP32-S3 boards. See
  [flashing.md](../flashing.md#esp32-s3-xiao-esp32-s3-and-rak3112).
- **ESP32-S3 boards: an image you build yourself accepts firmware from anyone in WiFi range while its
  update hotspot is open**, unless you build it with your own key. Read
  [Dev builds accept updates from anyone](../flashing.md#dev-builds-accept-updates-from-anyone) first.

Check the result. A repeater, room server or sensor prints a text console on its USB serial port.
Open the port, press Enter and type `ver`:

```text
ver
EmberMesh v1.19.0.1 (Build: 7 Dec 2026)
```

A companion talks the app protocol on that port, so use the phone app instead (step 5).

## 4. Set the radio preset

**Attach the antenna first.** Transmitting without one can damage the radio. A new node does not
transmit until this step is done, but a node that ran ZephCore transmits as soon as it starts.

**These boards have a power amplifier.** Their `set tx` value is not the power at the antenna. Before
you set the preset, choose a value that keeps to your region's power limit:

| Board | New node starts at | Highest `set tx` |
|---|---|---|
| RAK3401 1 W | 22: about 30 dBm (1 W) | 22: about 30 dBm |
| Heltec T096 | 9: about 22 dBm | 22: about 28 dBm |
| Heltec V4 and V4-R8 | 10: about 22 dBm | 22: about 28 dBm |
| LilyGo T-Beam 1W | 10: about 20 dBm | 22: about 32 dBm |
| B&Q Station G2 | 7: about 27 dBm | 19: about 35 dBm |

`get tx` and `set tx <dbm>` show and change it. See [cli.md](../cli.md#radio).

A new node listens but does not transmit until you set a radio preset. The build default may be
illegal where you are. Use the frequency, bandwidth, spreading factor and coding rate that your
local mesh uses and that are legal in your region. In the USB console (or the app's CLI):

```text
set radio <freq>,<bw>,<sf>,<cr>
reboot
get radio.active
```

`<freq>` is in MHz and `<bw>` in kHz, with no spaces. After the reboot the reply to
`get radio.active` must show `tx_enabled=1 (open)`. If it shows `tx_enabled=0`, no preset is
set (`not configured`), a change waits for a reboot (`pending reboot`), or
the radio has not taken the settings (`settings not applied`). The app's radio settings
do the same thing. See [After flashing](../flashing.md#after-flashing) and
[differences.md](../differences.md#transmit-guard).

A node upgraded in place from ZephCore keeps its preset. A KISS modem stores no preset: the host
sends `SET_RADIO` after every boot.

## 5. Connect the phone app (companion)

1. Power the companion node and enable Bluetooth on the phone.
2. In the MeshCore app, add a device and pick the node from the scan list.
3. When the phone asks for a PIN, enter `123456`. This is the default.
4. Change the PIN in the app. The default is public, and with it anyone who can pair can export
   the node's identity key.

Pairing needs LE Secure Connections, so very old phones cannot pair. Re-pair after any move from
ZephCore: the bonds do not carry over.

For a cable connection, plug the node into the phone or computer over USB and choose USB in the
app.

The exact menu names depend on the MeshCore app version you use.

## 6. Name the node and send an advert

An advert tells other nodes you exist. Until you send one, they cannot see you.

Set a name in the app, or in the CLI:

```text
set name <name>
advert
```

`advert` sends a flood advert and replies `OK - Advert sent`. `advert.zerohop` reaches direct
neighbors only. If the reply is `Err - radio not configured` or
`Err - radio change pending, reboot to apply`, go back to step 4. A name may not contain
`[ ] \ : , ? *`.

On a companion, send the advert from the app.

To place the node on a map, set its position with `set lat <deg>` and `set lon <deg>`.

## Repeaters, room servers and sensors

These roles have no phone link. You configure them on the USB console, or remotely from the app
as an admin.

1. Set a real admin password. The default is a known value, and the console warns about it at
   every boot:

   ```text
   password <new>
   ```

   The password is at most 15 characters. An empty one is refused.
2. Set the radio preset (step 4), a name and an advert (step 6).
3. Repeaters usually run with a position set: `set lat`, `set lon`.
4. On a room server, `set guest.password <pw>` sets the guest password, and `room.post <message>`
   posts as the server.
5. To manage the node over the air, log in to it from the companion app as admin, with the admin
   password. Remote CLI commands from a client are checked for replay, so keep the app's clock
   right.

All commands are in [cli.md](../cli.md). To update the node later without a cable, see
[ota.md](../ota.md).

## Common questions

### Why does the node show the wrong time?

The node's clock runs in UTC, as in MeshCore. `clock` and `time` on the CLI always show UTC. The
screen shows local time only after you set your offset from UTC in hours:

```text
set tz.offset -7
```

Quarter hours are allowed, for example `5.75`. The offset is manual: there is no automatic
daylight saving, so change it yourself when the clocks change.

The app's time sync sends UTC. A node whose clock is ahead does not step it back: it slews the
clock at 11/12 speed until it matches. A clock that looks a few hours ahead is usually correct UTC
shown without an offset. See [cli.md](../cli.md#clock).

### Why does the app show an old GPS position?

The app reads its node's own position only when it connects (in the reply to its start request).
The companion protocol has no "position changed" message, in MeshCore, ZephCore or EmberMesh, so
disconnect and reconnect after you move to see the new position. A GPS fix updates the position
in the node's memory, so an app that connected before the first fix (which can take minutes
after boot) keeps the old saved position until it reconnects or is restarted. The node's screen
and the telemetry are live. See [differences.md](../differences.md).

To share the position with other nodes, set what adverts carry with `set advert.loc share` (or
`gps advert share`), and allow location in the app's telemetry settings. See
[cli.md](../cli.md#gps).

## Where to go next

- [cli.md](../cli.md): every command and setting.
- [ota.md](../ota.md): update a node over the air.
- [flashing.md](../flashing.md): restore a backup, recover a node, flash other firmware.
- [companion-wifi.md](../companion-wifi.md): the phone app over WiFi on the XIAO ESP32-S3.
- [observer.md](../observer.md) and [bridges.md](../bridges.md): the extra ESP32-S3 roles.
- [lua-apps.md](lua-apps.md): small Lua apps from the microSD card of a LilyGo T-Deck.
- [Architecture](../develop/architecture.md), [Porting to a new board](../develop/porting.md) and
  [Contributing](../develop/contributing.md), if you want to change the firmware.
