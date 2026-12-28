# Over-the-air updates

How to update a node's firmware without a USB cable, and how maintainers sign the releases that
make this safe. The first half is for node owners. The second half,
[Signing releases](#signing-releases), is for maintainers.

## Which update path your node has

| Node | Path | Where it is covered |
|---|---|---|
| Any nRF52840 board | Bluetooth LE DFU through the bootloader | [nRF52840 boards](#nrf52840-boards-ble-dfu) |
| nRF52840 board with the GDFU bootloader (tested on one board) | GFSK radio DFU through the bootloader | [GDFU](#nrf52840-with-the-gdfu-bootloader) |
| XIAO ESP32-S3: companion, repeater, room server, and the bridge repeaters (`repeater_bridge_rs232`, `repeater_bridge_espnow`) | A WiFi hotspot on the node and an upload page (the bridge does not run in the OTA mode) | [ESP32-S3 boards](#esp32-s3-boards-wifi-hotspot) |
| XIAO ESP32-S3: repeater and room server uplink images (`repeater_uplink`, `room_server_uplink`) | The upload page on the node's address on your WiFi network (its uplink station). No hotspot | [Uplink images](#uplink-images) |
| XIAO ESP32-S3: observer | The upload page on the observer's own network address | [Observer](#observer) |
| XIAO ESP32-S3: sensor, KISS modem | None. Flash over USB | [flashing.md](flashing.md#esp32-s3-xiao-esp32-s3-and-rak3112) |
| XIAO nRF54L15 | None. Flash over SWD | [flashing.md](flashing.md#xiao-nrf54l15-swd) |
| RAK3112, Heltec V3, V4 and V4-R8, B&Q Station G2, LilyGo T-Beam Supreme | Released, marked Untested. The same ways as the XIAO ESP32-S3, for the roles each board has | [ESP32-S3 boards](#esp32-s3-boards-wifi-hotspot) |
| LilyGo T-Beam 1W | Released. The same ways as the XIAO ESP32-S3 | [ESP32-S3 boards](#esp32-s3-boards-wifi-hotspot) |
| LilyGo T-Deck | Released. Four ways, all from the device's Firmware update app: web upload, a URL, Bluetooth, or a live hotspot | [LilyGo T-Deck](#lilygo-t-deck) |

On a node with no OTA path, `start ota` replies `Err: no OTA in this build - flash over USB`.

## Get the update file

Each release publishes these files. Take the one named for your board and role. A file name carries
the release's tag, `<tag>`, for example `v1.19.0.2` (releases up to v1.19.0.1 have names without
it).

| Node | File | Notes |
|---|---|---|
| nRF52840 | `<board>_<role>-<tag>-ota.zip` | For example `xiao_nrf52840_repeater-v1.19.0.2-ota.zip`. A DFU package for the bootloader |
| XIAO ESP32-S3 (companion, repeater, room server) | `xiao_esp32s3_<role>-<tag>.ota` | Signed. The role in the name is `companion`, `repeater`, `room_server`, `repeater_uplink` or `room_server_uplink` |
| XIAO ESP32-S3 (any role) | `xiao_esp32s3_<role>-<tag>-merged.bin` | Whole-flash image for a USB flash, not for OTA |
| Other ESP32-S3 boards | `<board>_<role>-<tag>.ota` | For example `station_g2_repeater-v1.19.0.2.ota` or `lilygo_tbeam_supreme_repeater-v1.19.0.2.ota`. The Heltec boards and the T-Beam Supreme have no uplink files. A node refuses a package made for another board |

Check the file against `SHA256SUMS` from the same release before you use it.

If you build the firmware yourself, `cargo xtask build` writes the same files, with three
differences. Their names have no `<tag>` (`xiao_nrf52840_repeater-ota.zip`). An ESP32-S3 `.ota` is unsigned, and a build made without an OTA key is a dev build
(see [Dev builds](#dev-builds)). See [building.md](building.md#ota-packages).

## nRF52840 boards (BLE DFU)

An nRF52840 node updates through its bootloader, which accepts a new image over Bluetooth LE. You
put the node into the bootloader, then send it the `-ota.zip` with a phone app.

You need:

- The `-ota.zip` for your board and role.
- A phone with the **nRF Device Firmware Update** or **nRF Connect** app.

### Enter the bootloader

Use either way.

**From the phone (companion only).** A companion node has a buttonless DFU service (UUID
`00001530-1212-efde-1523-785feabcd123`). A phone that is bonded to the node can start DFU from the
app. The node accepts the request only on an authenticated link, so pair the phone first.

**From the CLI (any role).** Send `start ota` to the node's CLI (see [cli.md](cli.md)):

```text
start ota
OK - rebooting to BLE OTA DFU
```

### Send the package

1. In the app, scan for the node. The bootloader advertises as **AdaDFU**, at the node's address
   plus one.
2. Select the `-ota.zip` and start the update.
3. Wait for the app to report success. The node restarts into the new firmware.

Notes:

- **Connect to AdaDFU by hand if the app hangs.** The DFU app may try to reconnect to the node's
  old address and wait for it. Cancel, scan again, and pick AdaDFU yourself.
- **Packet receipt notifications.** Set them to a value from 8 to 10 if the app lets you.
- **Stale service lists.** The node's service list (handles) is ZephCore's, and when an update
  changes it, the node sends Service Changed to a bonded phone that subscribed to it, 1 s after the
  phone's link is encrypted; the phone then reads the services again. Android does not subscribe
  by itself: in nRF Connect, enable indications on Service Changed (Generic Attribute service) once
  and the node remembers it for that bond. A phone bonded to an EmberMesh release from before this
  service list, or one that never subscribed, may keep the old list: use "Refresh services" in
  nRF Connect on the node once.
- **The stock bootloader does not check signatures.** While the node is in DFU mode, anyone in
  Bluetooth range can flash it. Keep the window short: start DFU only when you are ready to send
  the package, and do not leave a node in DFU mode.
- **Install the OTAFIX bootloader before relying on BLE updates.** It is a build of the Adafruit
  bootloader that falls back to OTA DFU when there is no valid app, so a failed update does not
  leave a node that cannot be reached over the air. **Not on a LilyGo T-Echo Lite:** there is no
  OTAFIX build for it, and the T-Echo's is not for it; keep its stock bootloader. Get the `update-*.uf2` for your board from
  [github.com/oltaco/Adafruit_nRF52_Bootloader_OTAFIX](https://github.com/oltaco/Adafruit_nRF52_Bootloader_OTAFIX)
  (on a XIAO nRF52840, use the Sense build if `INFO_UF2.TXT` shows a Sense Board-ID) and copy it to
  the board's UF2 drive. Back up first
  ([flashing.md](flashing.md#nrf52840-backup-restore-and-recover)), and restore the data afterwards:
  older bootloaders stage the new bootloader inside the data area, so the install can damage
  `/lfs`.

  With the stock bootloaders (Adafruit 0.6.1 on the XIAO nRF52840, RAK's 0.4.3 on the RAK3401),
  BLE DFU was unreliable in testing: an update started from a bonded link (buttonless) stalled at
  "Initializing DFU", and after a BLE DFU the host gave up on the board's USB port until it was
  unplugged. With OTAFIX 0.9.2-OTAFIX2.3 both paths completed and USB came back by itself. In
  OTAFIX the bootloader advertises with a board name (`XIAO_DFU`, `3401_DFU`) instead of AdaDFU.

## nRF52840 with the GDFU bootloader

[GDFU](https://github.com/embermesh-rs/gdfu-bootloader) is a bootloader that updates over the LoRa
chip's GFSK radio instead of Bluetooth. It is a fork of the OTAFIX bootloader. Its USB side is the
same: the UF2 drive on a double reset, and serial DFU.

**Installing it takes Bluetooth DFU away.** A board with GDFU cannot be updated over Bluetooth
until you put another bootloader back.

### The updaters EmberMesh ships

EmberMesh releases carry fixed GDFU updaters, version `gdfu-2026.12.3-em1`. They feed a running
watchdog during a radio update. They are DFU bootloader packages in the release's tools bundle
(`embermesh-tools-<tag>.tar.gz`), with GDFU's licence as `tools/gdfu-LICENSE.txt`. The files are
pinned by SHA-256 in `.github/gdfu.lock`.

| Board | Package prefix | SoftDevice |
|---|---|---|
| XIAO nRF52840 | `xiao_nrf52840` | S140 7.3.0 |
| XIAO nRF52840 Sense | `xiao_nrf52840_sense` | S140 7.3.0 |
| RAK3401 1 W | `rak3401_1w` | S140 6.1.1 |
| RAK4631 | `rak4631` | S140 6.1.1 |
| Heltec T114 | `heltec_t114` | S140 6.1.1 |
| Seeed SenseCAP Solar Node P1 | `seeed_sensecap_solar` | S140 7.3.0 |

Each board has one package per radio band: 433, 868 and 915 MHz. The file is
`<prefix>_<band>_update-gdfu-2026.12.3-em1.zip`. Pick the band your radio hardware is built for and
your region allows. `INFO_UF2.TXT` does not show the band. To change it, install the same version
again.

**These builds are not tested on hardware**, with one exception: the watchdog fix on one XIAO
nRF52840 Sense at 915 MHz. Expect bugs. A bootloader that fails to install can need an SWD probe to
recover.

The GDFU package replaces the bootloader the board has: the maker's stock bootloader, OTAFIX, or an
older GDFU. It keeps the SoftDevice. The install rules refuse a board when:

- the Board-ID is not one the package is for (with GDFU or OTAFIX installed, it must be exactly the
  package's own);
- `INFO_UF2.TXT` has no `SoftDevice:` line, or names another SoftDevice;
- the installed GDFU is newer, or the same and you did not ask to reinstall.

A Solar Node P1 that shipped with the XIAO bootloader is refused. So is any board whose bootloader
does not report its SoftDevice. Back up before you install
([flashing.md](flashing.md#nrf52840-backup-restore-and-recover)), and check the data afterwards.

A RAK3401 and a RAK4631 with the stock bootloader report the same Board-ID. The tools cannot tell
them apart: pick the board you really have.

### How to go back

- **XIAO nRF52840, Sense and RAK3401.** The release's OTAFIX package can replace GDFU. The
  Board-ID must match, and `INFO_UF2.TXT` must show the same SoftDevice.
- **RAK4631, Heltec T114 and SenseCAP Solar Node P1.** EmberMesh ships no OTAFIX package for them.
  Double-tap reset and copy the maker's or OTAFIX's bootloader `update-*.uf2` for your exact board
  to the UF2 drive. This has not been tested from GDFU.

### Starting a radio update

On a node whose bootloader version starts with `gdfu-` (`get bootloader.ver` shows `> gdfu-...`),
`start ota` replies with the target ID the bootloader announces on the radio, then reboots into it:

```text
start ota
OK: 0x<8 hex digits>
```

- **Tested on one board.** A XIAO nRF52840 (Sense build) with GDFU 2026.12.3 and its 915 MHz
  profile, and an ESP32-S3 running the `gdfu-proxy` sender: `get bootloader.ver` replied
  `> gdfu-2026.12.3`, and `start ota` replied `OK: 0x<id>` with the ID the bootloader beacons.
  The `-em1` package installed on the same board, and its data was put back.
- **The upstream GDFU 2026.12.3 does not feed the watchdog**, and EmberMesh's 30 s watchdog keeps
  running across the reset. EmberMesh's `-em1` build feeds it. With the upstream release, start the
  sender within about 20 s of `start ota`: with no sender, the node reboots back into EmberMesh after about 25 s, and a transfer is cut by the
  watchdog partway. The app is already erased by then, so the node comes back in GDFU with the
  watchdog stopped; send the image again and it completes (about 4.5 minutes for a 300 KB
  repeater image at 10 dBm). With the watchdog fed, one transfer completes (about 2 minutes for the
  same image), and with no sender GDFU waits its own 10 minutes before booting EmberMesh again.
- **Your data is untouched** by an app update: identity, settings, `/lfs` and bonds stay.
- **The image is sent with GDFU's own tool.** EmberMesh's `-ota.zip` is for the Adafruit
  bootloader and may not be what GDFU takes: check GDFU's documentation.
- **EmberMesh signing does not cover it.** The signed `.ota` format is for the ESP32-S3. On an
  nRF52840 the bootloader receives the image and the node's firmware never sees it.
- **GDFU does not check who made an image.** The radio link has checksums but no signature and no
  password. While a node waits in GDFU, anyone in radio range with a sender can install firmware on
  it, and that firmware could read the node's identity key. A node with no app waits like that until
  it gets one. Start it only when you are ready to send, and do not leave a node waiting.
- **The buttonless DFU request and the display's "enter DFU" action also enter GDFU** on such a
  board, as they write the same request for the bootloader. A phone app waiting for Bluetooth DFU
  will not find the node.
- **A remote admin can start it**, as in ZephCore. Installing GDFU does not change who can.
- **OTAFIX can replace it** where EmberMesh ships an OTAFIX package: see
  [How to go back](#how-to-go-back).
- Keep the radio rules of your region in mind: the GFSK transmissions of the bootloader are not
  under EmberMesh's control.

## ESP32-S3 boards (WiFi hotspot)

### Switching between feature sets

The repeater and room server come in two images: the plain one (`repeater`, `room_server`) and
the one with the MQTT broker uplink (`repeater_uplink`, `room_server_uplink`). The signed header of
a package names the board and the *node role*, and both images of a role carry the same one
(`repeater` or `room-server`). A node running either image therefore accepts the package of the other:
upload `xiao_esp32s3_repeater_uplink-<tag>.ota` to a plain repeater to add the uplink, and
`xiao_esp32s3_repeater-<tag>.ota` to take it away. Nothing else changes: the node keeps its identity and
settings, and the uplink's files stay on flash unused by the plain image. Both images are signed
with the same key. The size limit is the same OTA slot for both.

The two images update in different ways. The plain image opens a hotspot (below). The uplink
image has no hotspot: it takes the update on its WiFi station, so its uplink must be on and
connected to your network (see [Uplink images](#uplink-images)). So:

- **Plain to uplink:** through the hotspot of the plain image, as below.
- **Uplink to plain, or to a newer uplink image:** through the uplink image's station. If the
  uplink is off or cannot join your network, flash over USB instead
  ([flashing.md](flashing.md#esp32-s3-xiao-esp32-s3-and-rak3112)).

The companion and the plain repeater and room server on the XIAO ESP32-S3 update through a WiFi
hotspot that the node opens on request. You join the hotspot from a laptop or phone and upload one file.

The node checks every update before it uses it:

- The file must be signed with the release key built into the firmware. **A [dev build](#dev-builds)
  has no key and skips this check.**
- It must be for this board and this role.
- It must hash to the value in its signed header.

It writes the new image into the spare one of its two app slots, so the running image is never
overwritten. If the new image then crashes twice in a row before it proves itself, the node goes
back to the old one.

You need:

- The `.ota` for your board and role.
- A device with WiFi that can run a browser or `curl`.
- Physical access to the node, or at least WiFi range of it.

### Update

1. Send `start ota` to the node's CLI (see [cli.md](cli.md#how-to-send-commands)). The node replies
   and reboots into OTA mode:

   ```text
   start ota
   Started: http://192.168.100.1/update
   ```

   If `ota.ap` is `password` (see [Protect the hotspot](#protect-the-hotspot)), the reply also
   shows the key:

   ```text
   Started: http://192.168.100.1/update (WPA2 key 7G2K9XQ4MB8VD3HT)
   ```

   On a companion, Bluetooth is off in OTA mode, so the phone app disconnects. The mesh keeps
   running.

   If the node cannot take an update now, it does not reboot and replies with an error instead:

   | Reply | Meaning |
   |---|---|
   | `Error starting OTA: -5` | No OTA partition table (see [Your first OTA update](#your-first-ota-update)), the running image is not confirmed yet (wait a minute), or an update was already installed in this run (it reboots into it) |
   | `Error starting OTA: -1` | OTA is refused on this node: its identity key is the OTA signing key |

2. Join the WiFi network **EmberMesh-OTA** from your laptop or phone. It is open unless you set
   a password. The node gives you an address by DHCP. At most 4 devices can join.

3. Upload the file, by either method:

   - Open <http://192.168.100.1/update> in a browser, choose the `.ota` file and press Upload. Keep
     the page open until it reports the result.
   - Or from a shell:

     ```sh
     curl --data-binary @xiao_esp32s3_repeater-v1.19.0.2.ota http://192.168.100.1/upload
     ```

     On another ESP32-S3 board, send its own `<board>_<role>-<tag>.ota`, for example
     `station_g2_repeater-v1.19.0.2.ota` or `lilygo_tbeam_supreme_repeater-v1.19.0.2.ota`. The node refuses a package
     made for another board.

     A good upload answers `OK` with status 200.

4. The node checks the package, writes it, reads it back and compares the hash. About 2 seconds
   after the `200 OK` it reboots into the new firmware.

5. Check with `ver` once the node is back:

   ```text
   ver
   EmberMesh v1.19.0.2 (Build: 7 Jan 2027)
   ```

   A pre-release adds its number: `EmberMesh v1.19.0.2-rc.1`.

The upload page shows the board, the role and the firmware version the node runs now. Use it to
pick the matching file.

To leave OTA mode without updating, send `stop ota`. The node replies `OTA stopped` and reboots to
normal operation. Outside OTA mode it replies `OTA not active`. Sending `start ota` while in OTA
mode replies `OTA already active` and does not extend the time limits.

### A repeater with an extension

A repeater can be built with an [extension](extensions.md). In OTA mode it runs without it, so an
extension that crashes at every start cannot stop the update. The extension is back at the next normal
start.

### Protect the hotspot

By default the hotspot is open, so anyone in range can join it. On a release image they still cannot
install anything that is not signed with the release key. **On a [dev build](#dev-builds) they can
install any firmware for that board and role.** To keep others off the network, make the
repeater or room server use WPA2:

```text
get ota.ap
> open
set ota.ap password
OK - ota.ap=password
```

`set ota.ap open` goes back. `ota.ap` exists on the plain ESP32-S3 repeater and room server
only. The companion has no such setting, and its hotspot is open. The uplink images have no
hotspot, so there `get ota.ap` replies `??: ota.ap` (as on the observer); a stored value is kept
and applies again after a move back to the plain image.

With `password`, each `start ota` draws a new random 16-character key and shows it in the reply.
The key works for that OTA mode only. It is never logged and is not the admin password. If the node
loses power between `start ota` and the OTA boot, it does not fall back to an open hotspot: it
starts no hotspot and reboots to normal operation. Send `start ota` again.

### Limits

The OTA mode closes by itself, and the node reboots to normal operation, when any of these happen:

| Limit | Value |
|---|---|
| No upload progress | 600 seconds. Joining the network and loading the page do not count as progress. At least 4096 bytes of an upload do |
| Total time in OTA mode | 1200 seconds from when the hotspot comes up. Nothing extends it. It also ends an upload in progress |
| One upload | The image size at 20 KiB per second, plus 60 seconds |

The largest upload is the spare slot size plus a 160-byte header: 1776 KiB or 1816 KiB of image,
depending on which slot is the spare. Release images are built to fit the smaller one.

### When an upload is refused

The node answers with an HTTP status and a one-line reason, `FAIL: <reason>`. The old firmware
keeps running after every failure.

| Status | Meaning |
|---|---|
| 200 | Installed. The node reboots into the new image |
| 400 | The package is wrong: not an OTA package, wrong board, wrong role, unsigned, bad signature, hash mismatch, wrong length, not an ESP32-S3 app image, or a key block this node does not accept |
| 408 | The request was too slow: its head took more than 10 seconds, the 160-byte package header did not follow within 10 seconds, the upload ran past its time, or the connection went quiet for 15 seconds |
| 409 | Another upload is in progress (one whose package header has passed its checks) |
| 411 | No `Content-Length`. Send the file as one plain body |
| 413 | The package, or the image length its header declares, is larger than the spare slot |
| 500 | The flash or the boot selection failed. After a failed boot selection the node takes no further update until it restarts, and it reboots right away (the observer too) |
| 501 | A `Transfer-Encoding` was used. Not supported |
| 503 | Not now: the node has no OTA partition table (see [Your first OTA update](#your-first-ota-update)), the running image is not confirmed yet, the OTA window closed, or an update was already installed |

**Not confirmed yet.** A new image counts as unconfirmed until it has run for 60 seconds with the
mesh healthy. Until then the node refuses another update, because the other slot still holds the
image it would go back to. Wait a minute and upload again.

### Revert after a bad update

The new image starts as unconfirmed. If it fails to boot cleanly twice in a row, the node selects
the previous image again and restarts. Once the new image has run healthy for 60 seconds, the old
one is no longer the fallback. `get pwrmgt.bootreason` shows why a boot was not clean.

A revert protects against an image that crashes. It does not protect against one that runs but
does the wrong thing. Update one node first, and watch it before you do the rest.

### Downgrade

You can install an older signed release. The node checks the signature, the board and the role, not
the version number. The T-Deck compares the version too, and asks first (see
[Decide on the device](#decide-on-the-device)).

### Your first OTA update

OTA needs a flash layout with two app slots (`ota_0` and `ota_1`) and an `otadata` partition. A
node flashed before OTA existed has a layout with one slot. Flash it once over USB with
`cargo xtask flash`. That flash installs the new partition table and blanks `otadata`. The node's
identity, contacts and settings (`/lfs`) and its BLE bonds are not touched. After that, updates go
over the air. See [flashing.md](flashing.md#esp32-s3-xiao-esp32-s3-and-rak3112).

Likewise, MeshCore's XIAO "format" UF2 does not reset an EmberMesh node's BLE bond store. To drop
the bonds, use the CLI `erase` (see [cli.md](cli.md)).

## Uplink images

The `repeater_uplink` and `room_server_uplink` images have no hotspot. They update like the
observer: `start ota` opens the upload page on the address the node has on your WiFi network,
through the same station the broker uplink uses. The node does not reboot into an OTA mode, and
the mesh and the broker sessions keep running during the upload. The package is checked exactly
as above (signature, board, role, hash), and after a good upload the node reboots into the new
image.

The station runs only while the uplink is on. Set it up once (see [cli.md](cli.md)):

```text
set uplink.wifi.ssid <your network>
set uplink.wifi.psk <its password>
set uplink.enable on
reboot
```

No broker needs to be set for OTA: the station joins the network either way. `get uplink.status`
shows `wifi=up` once it has joined.

1. Send `start ota` to the node's CLI:

   ```text
   start ota
   Started: http://<node address>/update
   ```

   The other replies:

   | Reply | Meaning |
   |---|---|
   | `Error starting OTA: WiFi is off - set uplink.wifi.ssid, uplink.wifi.psk, uplink.enable on, then reboot` | The uplink is off this boot, so the station does not run. Set it up as above. `uplink.enable` applies at the next reboot |
   | `Error starting OTA: WiFi not connected - check uplink.wifi.ssid, uplink.wifi.psk and get uplink.status` | The station runs but has no address on your network yet: wait, or fix the WiFi settings |
   | `OTA already active` | The page is open. This does not extend its time limits |
   | `Error starting OTA: -5`, `-1` | As for the hotspot nodes (see [Update](#update)); `-5` also when the upload page failed to start |

2. From a machine on the same network, open that address in a browser, or use `curl --data-binary
   @xiao_esp32s3_repeater_uplink-<tag>.ota http://<node address>/upload`. Any package for the node's
   board and role installs, so `xiao_esp32s3_repeater-<tag>.ota` moves the node back to the plain
   image.
3. Send `stop ota` when you are done (`OTA stopped`; `OTA not active` if the page was not open).
   The page also closes by itself after 600 seconds with no upload progress, or 1200 seconds after
   `start ota`. The node keeps running. A failed boot selection (status 500) reboots it on its old
   image.

**Who can reach the page.** The station's upload page has no key of its own: while it is open,
any host on the node's network can load it and post a package, whatever the WiFi security of that
network. There is no WPA2 session key as on the hotspot, and `ota.ap` does not apply: a stored
`ota.ap password` from the plain image does not carry over to the uplink image (it is kept and
applies again after a move back). What gets flashed is still protected by the package check:
only a package signed with the release key, for this board and role, installs. Open the page only
when you are about to upload, on a network you trust, and close it with `stop ota` afterwards.

If the station cannot be used, USB flashing always works
([flashing.md](flashing.md#esp32-s3-xiao-esp32-s3-and-rak3112)).

## Observer

The observer is on your WiFi network as a station, not a hotspot. It does not reboot into an OTA
mode: it keeps running, and `start ota` opens the upload page on the address it already has. After
a good upload it reboots into the new image. It also reboots after a failed boot selection (status
500), on its old image, because it can take no further update in that run.

1. On the USB console, send `start ota`:

   ```text
   start ota
     -> Started: http://<observer address>/update
   ```

   `<observer address>` is the address the observer got from your network. If it has none yet, the
   reply is `Error starting OTA: -115`. Wait until `get wifi.status` says `connected`. The other
   errors are those of the hotspot nodes (see [Update](#update)). While the page is open,
   `start ota` replies `OTA already active` and does not extend its time limits.
2. From a machine on the same network, open that address in a browser, or use `curl --data-binary
   @xiao_esp32s3_observer-<tag>.ota http://<observer address>/upload`.
3. Send `stop ota` when you are done. The page also closes by itself after 600 seconds with no
   upload progress, or 1200 seconds after `start ota`. The observer then keeps running.

`start ota` and `stop ota` are not listed in the observer's `help` banner. A node on an open
network is open to everyone on it, so use this only on a network you trust. The package is still
checked as above. The XIAO ESP32-S3 observer's `.ota` is a release asset ([observer.md](observer.md)); for your own
build, sign it yourself (see [Signing releases](#signing-releases)).

## LilyGo T-Deck

If a release has no `.ota` for it, build the package yourself (see [building.md](building.md#ota-packages)). It
has no reboot into an OTA mode and no OTA hotspot of the ESP32-S3 boards above. Updates go through
the **Firmware update** app on the device, in one of four ways. All four stage the image only:
nothing boots from it until you decide on the device (see [Decide on the device](#decide-on-the-device)).

| Way | Use it when | You need |
|---|---|---|
| [Web upload](#web-upload-over-your-wifi) | The T-Deck and your computer are on the same WiFi network | A saved WiFi network, a browser |
| [Update URL](#update-from-a-url) | You host the `.ota` file on a server the T-Deck can reach | A saved WiFi network and URL |
| [Bluetooth upload](#bluetooth-upload) | There is no WiFi, or you do not want the T-Deck on it | A PIN of your own, a paired phone or computer |
| [Live hotspot](#live-hotspot) | There is no WiFi network to share | A device with WiFi |

Only one update runs at a time. The app refuses a new one while another is running or staged, and
until the running image has confirmed itself (about 60 s after a restart; the page says "Wait:
new firmware is still being tested.").

### Web upload over your WiFi

1. In the app, select **Settings...** and enter your WiFi network's name and password, then save.
   (The password is not shown again. It is saved as `wifi.ssid` and `wifi.pwd` in the prefs.)
2. Select **Web upload**. The T-Deck joins the network. The WiFi row shows its address, and the
   screen shows the upload address (**Open**) and a one-window code (**Code**, in large type):

   ```text
   Open  http://<address>/u
   Code  K7QM-2XPA
   ```

   The code has eight symbols: digits, and letters except I, L, O and U. If you type O it counts as
   0, and I or L counts as 1. **Show QR code** displays the address and the code as a QR code to scan,
   with both written under it too.
3. On a computer or phone on the same network, open the address (the page asks for the code if
   you typed it without one, or scanned nothing). Type the code. Choose the `.ota` file and upload.
4. Decide on the device.

The code is eight letters and digits and is good only for this window. The page's box puts
the dash in by itself after the fourth symbol, and takes it with or without the dash, in any
case, when pasted. The page removes it from
the address bar at once, but a browser may keep it in its history, so close the window on the
device when you are done (select **Web upload** again).

Limits:

| Limit | Value |
|---|---|
| Wrong codes from one address | 5. That address is shut out for the rest of the window |
| Wrong codes from all addresses | 20. The window closes, and the device and page say someone may be trying codes |
| Failed or aborted uploads | 3. Uploads are refused until you close and reopen the window |
| Any discard | Uploads are refused until you reopen the window |
| No upload progress | 10 minutes closes the window |
| Whole window | 20 minutes |

A reopened window has a new code. WiFi turns itself off 10 minutes after its last use.

### Update from a URL

The T-Deck can fetch a package itself.

1. Select **Settings...** and set the WiFi network (as above), the **Update URL**, and optionally
   the **Expected SHA-256** (64 hex characters).

   ```text
   http://<update-host>/<path>/tdeck.ota
   ```

2. Select **Check for update**. The page shows "Update available: `<version>`" with the size, or
   says that the version is the same as the running one, or older. **Install** (or
   **Install anyway...**) downloads it.
3. Decide on the device.

The URL:

- Is `http` or `https`, up to 200 bytes (up to 178 with an expected SHA-256). The host is a name or
  an IPv4 address, not an IPv6 address, and has no `user@`. It should be a direct link to the
  file. The server may redirect up to 5 times, but never from `https` to `http`.
- May name a machine on your own network. A host with no dot, or ending in `.local`, `.lan` or
  `.home.arpa`, or a private IPv4 address, counts as local. A public URL may not redirect to a
  local address.
- Is saved on the device and never logged.
- Must be served without chunked or compressed encoding: those responses are refused. A download
  that stalls resumes up to 3 times, only if the server gave a strong `ETag` and answers with
  exactly the missing bytes.

The T-Deck does not check the server. Over `https` the certificate is not verified, and plain
`http` is not encrypted either; the decision sheet marks both ("Server identity not verified
(https)", "Not encrypted, server not verified (http)"). Trust in the file comes from its
signature, or for an unsigned or foreign file from the SHA-256 you saved: with no saved SHA-256,
or one that does not match, the update fails ("Unsigned file. Save its SHA-256 in Settings to
install it from the URL."). Check for update is refused while the hotspot is on.

### Bluetooth upload

The T-Deck takes a package over Bluetooth from the flasher's update page, which runs in a browser
with Web Bluetooth, so you need a browser that supports it. Bluetooth uploads are taken only when
all of these hold:

- Bluetooth is on.
- The Bluetooth PIN is not the default (123456). Set your own in Settings, Bluetooth, PIN, then
  **restart the T-Deck**. The phone app cannot change this PIN: `SET_DEVICE_PIN` is disabled on the
  T-Deck.
- The phone or computer was **paired after** the PIN was set and the T-Deck restarted. A device
  paired under the default PIN is not trusted: forget the T-Deck on that device and pair again.
- Uploads are not locked.

The **Bluetooth upload** row shows which of these is missing:

| Row | Meaning | What to do |
|---|---|---|
| `off` | Bluetooth is off | Turn it on in the quick settings shade |
| `set a PIN` | The PIN is the default | Select the row to open the PIN setting |
| `restart needed` | A new PIN is saved but not in use yet | Restart the T-Deck |
| `pair again` | Paired devices exist, but none under your PIN | Forget the T-Deck on the device, pair again |
| `locked` | See below | Select the row to unlock |
| `busy` | Another update runs or is staged | Wait or finish it |
| `ready` | Uploads are taken | |

Then open the flasher's update page, connect to the T-Deck, choose the file and send it. The
screen shows "Receiving over Bluetooth from `<xx:xx>`" (the last two bytes of the sender's
address) and a progress bar. Decide on the device. The T-Deck keeps advertising while connected so
the browser on the same phone can find it, but only one device can be connected.

**The lock.** Three failed or aborted Bluetooth uploads, or any discard of an update from any
source (also a timeout of the decision), lock Bluetooth uploads. A success never takes a failure
back. The page then says "Bluetooth updates are locked after failed or discarded updates."
Select the **Bluetooth upload** row (`locked`) on the device to allow them again. The lock
survives a software reset or crash. A power-off clears it.

An upload that stalls for 30 seconds, or has not finished after 15 minutes, fails. A lost
connection fails it with "The Bluetooth upload broke off. Nothing was installed."

### Live hotspot

The T-Deck can run the upload page on a WPA2 network of its own, without a reboot and while
Bluetooth stays on. Open it either way:

- On the device, select **Hotspot** in the Firmware update app. The SSID and **Key** rows show
  what to join, and the address and code are shown as for the web upload.
- From the phone app's command line, the USB console, or Bluetooth, send `start ota`:

  ```text
  start ota
  Started: http://192.168.100.1/update (WPA2 key <16-character key>)
  ```

Join the network **EmberMesh-OTA** with that key, open the address and upload the file. The
address the device shows has the window's code (`http://192.168.100.1/u#<code>`); the code is on
the device's screen only, not in the `start ota` reply. Then decide on the device.

The key is new for each window, comes from the hardware random source, and is never logged. The
hotspot is always WPA2: without a key it does not start. A mesh contact can never start it, even
one allowed to run remote commands (such a contact gets `Unknown command`). The reply with the
key goes only to a trusted link. The phone app may keep it in its command history, so treat that
history like the key. The key is useless once the window closes.

`start ota` and `stop ota` on the T-Deck:

| Command | Reply | Meaning |
|---|---|---|
| `start ota` | `Started: http://192.168.100.1/update (WPA2 key ...)` | The hotspot window is open |
| `start ota` | `OTA already active` | The hotspot you opened this way is open |
| `start ota` | `Error starting OTA: -5` | Something else is open or running: a window you opened on the device, an upload, a staged image or a download. The command never takes over a window you opened |
| `stop ota` | `OTA stopped` | Closed the hotspot that `start ota` opened |
| `stop ota` | `OTA not active` | No such hotspot, or an upload is running (it never cuts an upload short) |

Selecting **Hotspot** on the device while the `start ota` hotspot is open takes it over. The
window reopens with a new key and a new code (shown on the screen), because the key in the
`start ota` reply went to a client that may keep it; stations that joined with the old key are
dropped, and an upload running from the old window stops and must be started again. `stop ota`
then replies `OTA not active`.

`start ota` from the phone app's link (Bluetooth or TCP) is refused with `Error starting OTA: -5`
while the Bluetooth PIN is still the default (`123456`), whether the stack runs with it or the
saved PIN is it, since anyone in range can pair then and the reply carries the key. Set your own PIN
(and restart, so the stack runs with it) or use the USB console or the device's own **Hotspot**
row. A dev build (no OTA key built in) adds the dev-build warning to the `start ota` reply, as
the other ESP32-S3 images do. Limits are those of the web upload (10 minutes
without upload progress, 20 minutes in all, wrong codes), and every close stops the hotspot and
wipes its key.

### Decide on the device

When an upload or download is complete, the T-Deck checks the image, writes it to the spare slot,
reads it back and compares the hash. The page then says "Confirm on this device" and offers
**Review**. The screen lights if it was dark. For the first 1.5 seconds the sheet accepts only
**Discard**, so a key pressed for something else cannot install anything.

**Signed, newer image.** The sheet "Update ready" says the image is verified and signed by the
EmberMesh key. Choose **Restart now**, **Later** (it boots at the next restart; **Restart** and
**Discard staged update** stay on the page) or **Discard**. There is no time limit.

**Anything else** is custom firmware: unsigned, signed with another key, a build with no update
key, the same version or older, or an unreadable version. The sheet "Custom firmware" shows a
warning and the facts (trust, version, SHA-256, where it came from; `UNSIGNED`, `DOWNGRADE` for an
older version, "Same version as the running one", "No update key: accepts unsigned from anyone", and
the `http` or `https` server notes for a URL).
To install it, type the first 4 characters of the SHA-256 shown ("First 4 of the hash:"; upper or
lower case), then choose **Install & restart** or **Install, restart later**. A wrong code
installs nothing. You have 2 minutes; after that the image is discarded.

A pre-release is older than the final release of the same version, and `rc.9` is older than `rc.10`.
The pre-releases `v1.19.0.1-rc.1` to `rc.7` report `1.19.0.1`, like the final. So a T-Deck on one of
them takes a later pre-release of that version for older, and the final for the same version. Install
it with the code.

Any discard, and a timeout, also locks uploads: the web window until you reopen it, Bluetooth until
you unlock it.

### Recovery

- **Rollback.** A new image is on trial until it has run for about 60 seconds with the mesh
  healthy. If it fails to boot cleanly twice in a row, the T-Deck goes back to the previous image
  (as in [Revert after a bad update](#revert-after-a-bad-update)). Until it is confirmed, the
  T-Deck refuses another update.
- **Undo "Later".** Before the restart, select **Discard staged update**. The previous image is
  selected again. This counts as a discard and locks uploads. The T-Deck takes no other update
  before a restart: it answers "Restart the T-Deck first."
- **Unlock.** Web upload and hotspot: close and reopen the window. Bluetooth: select the `locked`
  row.
- **Stuck, or no way to update.** Flash over USB ([flashing.md](flashing.md#esp32-s3-xiao-esp32-s3-and-rak3112)).

A T-Deck image built without an OTA key is a dev build: the decision sheet says "No update key:
accepts unsigned from anyone". Never run one on a node you use (see [Dev builds](#dev-builds)).

## Dev builds

A firmware built without an OTA key is a dev build. It accepts unsigned `.ota` files, from anyone
who can reach the upload page. It says so in the `start ota` reply:

```text
Started: http://192.168.100.1/update (WARNING: dev build, unsigned updates accepted)
```

Never run a dev build on a node in the field. Releases are always built with the key. If you see
this warning on a node you did not build for testing, flash a release over USB.

## Signing releases

For maintainers. A signed package binds three things: which board, which role, and the exact bytes
of the image. The node holds the public half of the signing key. Only a package signed by the
private half installs.

### The package format

An `.ota` file is a 160-byte header followed by the plain app image. The header holds the board
name, the role name, the firmware version, the image length and its SHA-256, and an Ed25519
signature over all of that. The device reads the header first and refuses a package for another
board or role, or with a wrong signature, before it erases anything. After the write it reads the
image back and compares the hash. On a release build it also checks that the image carries the
same OTA key and the release flavour, so an update cannot drop or change the key, or turn a
release node into a bench one.

Every ESP32-S3 image embeds a key block: a marker, the 32-byte public key and a flavour byte
(release, or bench for images built with bench-only features). All zeros means a dev build.

### One-time setup

1. Make the key outside any git work tree (on Linux; `ota-keygen` does not run on Windows):

   ```sh
   cargo xtask ota-keygen ~/em-ota-key
   ```

   It writes `em-ota-signing-key.hex` (64 hex digits, mode 600) in the directory (mode 700), and
   prints the public key and the commands below. It refuses a directory in a git work tree and
   never overwrites a key.
2. Keep an offline backup of that file. If you lose it, nodes already in the field cannot be
   updated over the air to a build with a new key. They need a USB flash.
3. In the GitHub repository settings:
   - Set the **variable** `EM_OTA_PUBKEY` to the public key.
   - Set the **secret** `EM_OTA_SIGNING_KEY`, in the protected `release` environment, to the file's
     content.
   - On that environment, set required reviewers and limit deployments to the `v*` tags.

   `ota-keygen` prints the `gh` commands for this.

Rules:

- The OTA key is not a node identity. Never import it as a node's key, and never set
  `EM_OTA_PUBKEY` to a node's public key. A node whose identity key is the OTA key refuses OTA for
  that run.
- Use a separate throwaway key for testing. Never put the release key on a bench or in a script.
- Never print the key, commit it, or paste it into a log or an issue.

### Release flow

The Release workflow accepts pre-release tags (`v<version>-rc.<n>`) and final ones (`v<version>`);
the Prerelease workflow makes both (see
[contributing.md](develop/contributing.md#branches-and-releases)). Jobs that run build code
(cargo build scripts, proc-macros) have no secret and no environment. Only the two signing jobs run
in the protected `release` environment, and they run no cargo and no repository code but a few scripts.
Every job checks the files it gets from another job before it uses them: their SHA-256 must be the
ones that the other job gave as an output, which no third job can change. A file that is missing,
extra or changed stops the release (`.github/scripts/artifact-hashes.sh`). No job restores a cache
that an earlier run saved. The build jobs get the tag, and every image reports it as its version (see
[building.md](building.md#the-version)). The jobs:

| Job | Environment | What it does |
|---|---|---|
| `check` | none | Checks the tag against `embermesh/src/version.rs`, and looks up the `ember-meshcore` commit that every other job builds with. For a final release, it also checks that the summary `docs/releases/<tag>.md` is there, and which commit CI tested. The Prerelease workflow tags a separate commit. Its parent must be on `dev` and have passed CI and Firmware, or an earlier commit that differs only in documentation must have. |
| `signer` | none | Builds `xtask`, which the signing jobs run. |
| `scripts` | none | Uploads the release scripts, `.github/otafix.lock` and `.github/gdfu.lock` for the signing jobs and `publish`. |
| `build` | none | Builds the nRF images and the maint and wipe tools. |
| `esp-build` | none | Builds the XIAO ESP32-S3 images with `EM_OTA_PUBKEY`. The `.ota` files leave it unsigned. It fails if the variable is not 64 hex digits, or if an image reports another version than the tag (`.github/scripts/check-image-versions.py`). |
| `esp-sign` | `release` | Signs the `.ota` files with `EM_OTA_SIGNING_KEY` (one step, on standard input) and checks that each published ESP32-S3 file carries the release key (`.github/scripts/verify-esp-key.py`). |
| `em-web` | none | Builds the web flasher's wasm package, `em-web.tar.gz`. |
| `otafix` | none | Fetches the OTAFIX bootloader updaters pinned in `.github/otafix.lock`, checks their SHA-256 and repackages them as DFU packages. |
| `gdfu` | none | The same for the GDFU updaters pinned in `.github/gdfu.lock`, and checks that each image is built for its board and band. |
| `assemble` | none | Collects the files to publish, checks them (also that every image reports the version of the tag), writes the tools bundle `embermesh-tools-<tag>.tar.gz`. |
| `manifest-sign` | `release` | Makes `manifest.json` and signs it with `EM_MANIFEST_SIGNING_KEY`. It checks the signature against `EM_MANIFEST_PUBKEY`. |
| `publish` | none | Creates a draft release with every file and the signed manifest, checks that every file arrived, then publishes it: a `-rc.<n>` tag as a pre-release, a final one as the latest release. |

A release publishes the signed `.ota` files for the companion, repeater and room server, `-merged.bin` for every XIAO ESP32-S3 role (all named with the tag), and the
manifest and its signature for the [web flasher](flashing.md#web-flasher). The manifest key is a
second key, separate from the OTA key: the variable `EM_MANIFEST_PUBKEY` and the secret
`EM_MANIFEST_SIGNING_KEY` (also in the `release` environment). See the comments in
`.github/workflows/release.yml`.

### Sign by hand

To make a test package, build with a key and sign with the matching seed:

```sh
cargo xtask ota-keygen ~/em-ota-test-key
EM_OTA_PUBKEY=<public key printed above> cargo xtask build xiaos3 repeater
cargo xtask sign fw-esp/out/xiao_esp32s3_repeater.ota --key-file ~/em-ota-test-key/em-ota-signing-key.hex
```

`sign` signs the file in place and prints `signed <file>`. Instead of `--key-file`, `--key-stdin`
reads the 64 hex digits from standard input (on Windows `--key-file` is refused).

`sign` refuses:

- a key file in a git work tree, owned by someone else, readable by group or others (use
  `chmod 600`), or with more than one hard link;
- a dev image, a bench image, and an image built for a different public key;
- a package whose header does not match its image.

If no `--key-file` or `--key-stdin` is given, `sign` reads `EM_OTA_SIGNING_KEY`. That is for CI
only.
