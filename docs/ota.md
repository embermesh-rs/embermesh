# Over-the-air updates

How to update a node's firmware without a USB cable, and how maintainers sign the releases that
make this safe. The first half is for node owners. The second half,
[Signing releases](#signing-releases), is for maintainers.

## Which update path your node has

| Node | Path | Where it is covered |
|---|---|---|
| nRF52840 board (XIAO, Heltec T1, Heltec T096, T-Echo, RAK3401) | Bluetooth LE DFU through the bootloader | [nRF52840 boards](#nrf52840-boards-ble-dfu) |
| XIAO ESP32-S3: companion, repeater, room server, and the bridge repeaters (`repeater_bridge_rs232`, `repeater_bridge_espnow`) | A WiFi hotspot on the node and an upload page (the bridge does not run in the OTA mode) | [ESP32-S3 boards](#esp32-s3-boards-wifi-hotspot) |
| XIAO ESP32-S3: repeater and room server uplink images (`repeater_uplink`, `room_server_uplink`) | The upload page on the node's address on your WiFi network (its uplink station). No hotspot | [Uplink images](#uplink-images) |
| XIAO ESP32-S3: observer | The upload page on the observer's own network address | [Observer](#observer) |
| XIAO ESP32-S3: sensor, KISS modem | None. Flash over USB | [flashing.md](flashing.md#esp32-s3-xiao-esp32-s3-and-rak3112) |
| XIAO nRF54L15 | None. Flash over SWD | [flashing.md](flashing.md#xiao-nrf54l15-swd) |
| RAK3112 | Development and test only; not released | [flashing.md](flashing.md#esp32-s3-xiao-esp32-s3-and-rak3112) |

On a node with no OTA path, `start ota` replies `Err: no OTA in this build - flash over USB`.

## Get the update file

Each release publishes these files. Take the one named for your board and role.

| Node | File | Notes |
|---|---|---|
| nRF52840 | `<board>_<role>-ota.zip` | For example `xiao_nrf52840_repeater-ota.zip`. A DFU package for the bootloader |
| XIAO ESP32-S3 (companion, repeater, room server) | `xiao_esp32s3_<role>.ota` | Signed. The role in the name is `companion`, `repeater`, `room_server`, `repeater_uplink` or `room_server_uplink` |
| XIAO ESP32-S3 (any role) | `xiao_esp32s3_<role>-merged.bin` | Whole-flash image for a USB flash, not for OTA |

Check the file against `SHA256SUMS` from the same release before you use it.

If you build the firmware yourself, `cargo xtask build` writes the same files, with two
differences. An ESP32-S3 `.ota` is unsigned, and a build made without an OTA key is a dev build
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
  leave a node that cannot be reached over the air. Get the `update-*.uf2` for your board from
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

## ESP32-S3 boards (WiFi hotspot)

### Switching between feature sets

The repeater and room server come in two images: the plain one (`repeater`, `room_server`) and
the one with the MQTT broker uplink (`repeater_uplink`, `room_server_uplink`). The signed header of
a package names the board and the *node role*, and both images of a role carry the same one
(`repeater` or `room-server`). A node running either image therefore accepts the package of the other:
upload `xiao_esp32s3_repeater_uplink.ota` to a plain repeater to add the uplink, and
`xiao_esp32s3_repeater.ota` to take it away. Nothing else changes: the node keeps its identity and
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

- The file must be signed with the release key built into the firmware.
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
     curl --data-binary @xiao_esp32s3_repeater.ota http://192.168.100.1/upload
     ```

     A good upload answers `OK` with status 200.

4. The node checks the package, writes it, reads it back and compares the hash. About 2 seconds
   after the `200 OK` it reboots into the new firmware.

5. Check with `ver` once the node is back:

   ```text
   ver
   EmberMesh v1.19.0.1 (Build: 7 Dec 2026)
   ```

The upload page shows the board, the role and the firmware version the node runs now. Use it to
pick the matching file.

To leave OTA mode without updating, send `stop ota`. The node replies `OTA stopped` and reboots to
normal operation. Outside OTA mode it replies `OTA not active`. Sending `start ota` while in OTA
mode replies `OTA already active` and does not extend the time limits.

### Protect the hotspot

By default the hotspot is open. Anyone in range can join it, but they still cannot install
anything that is not signed with the release key. To keep others off the network as well, make the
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
the version number.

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
   @xiao_esp32s3_repeater_uplink.ota http://<node address>/upload`. Any package for the node's
   board and role installs, so `xiao_esp32s3_repeater.ota` moves the node back to the plain image.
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
   @xiao_esp32s3_observer.ota http://<observer address>/upload`.
3. Send `stop ota` when you are done. The page also closes by itself after 600 seconds with no
   upload progress, or 1200 seconds after `start ota`. The observer then keeps running.

`start ota` and `stop ota` are not listed in the observer's `help` banner. A node on an open
network is open to everyone on it, so use this only on a network you trust. The package is still
checked as above. The XIAO ESP32-S3 observer's `.ota` is a release asset ([observer.md](observer.md)); for your own
build, sign it yourself (see [Signing releases](#signing-releases)).

## LilyGo T-Deck

The T-Deck (a development and test image) takes updates through its own Firmware update app:
the web upload page on your WiFi, a download from an update URL, or Bluetooth. The image is
installed only after you decide on the device. See the T-Deck part of
[differences.md](differences.md#t-deck-on-device-ui).

The T-Deck image has the live hotspot (feature `handheld-hotspot`): it can also open the upload page on a WPA2 hotspot of its own, from the app's Hotspot row or with
`start ota` from the phone app's command line or the USB console (never from a mesh contact,
even one allowed to run remote commands). The `start ota` reply carries the hotspot's
one-session key: the phone app may keep it in its command history, so treat that history like
the key. The key is useless once the window closes (`stop ota`, on the device, or after its time
limits): the next hotspot has a new one. The window's code is shown on the device's screen
only.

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

1. Make the key outside any git work tree:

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

The Release workflow accepts pre-release tags only (`v<version>-rc.<n>`). Jobs that run build code
(cargo build scripts, proc-macros) have no secret and no environment. Only the two signing jobs run
in the protected `release` environment, and they run no repository code and no cargo. The jobs:

| Job | Environment | What it does |
|---|---|---|
| `signer` | none | Builds `xtask`, which the signing jobs run. |
| `scripts` | none | Uploads the release scripts and `.github/otafix.lock` for the signing jobs. |
| `build` | none | Builds the nRF images and the maint and wipe tools. |
| `esp-build` | none | Builds the XIAO ESP32-S3 images with `EM_OTA_PUBKEY`. The `.ota` files leave it unsigned. It fails if the variable is not 64 hex digits. |
| `esp-sign` | `release` | Signs the `.ota` files with `EM_OTA_SIGNING_KEY` (one step, on standard input) and checks that each published ESP32-S3 file carries the release key (`.github/scripts/verify-esp-key.py`). |
| `em-web` | none | Builds the web flasher's wasm package, `em-web.tar.gz`. |
| `otafix` | none | Fetches the OTAFIX bootloader updaters pinned in `.github/otafix.lock`, checks their SHA-256 and repackages them as DFU packages. |
| `assemble` | none | Collects the files to publish, checks them, writes the tools bundle `embermesh-tools-<tag>.tar.gz`. |
| `manifest-sign` | `release` | Makes `manifest.json` and signs it with `EM_MANIFEST_SIGNING_KEY`. It checks the signature against `EM_MANIFEST_PUBKEY`. |
| `publish` | none | Creates a draft release with every file and the signed manifest, then publishes it. |

A release publishes the signed `.ota` files for the companion, repeater and room server, `-merged.bin` for every XIAO ESP32-S3 role, and the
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
reads the 64 hex digits from standard input.

`sign` refuses:

- a key file in a git work tree, owned by someone else, readable by group or others (use
  `chmod 600`), or with more than one hard link;
- a dev image, a bench image, and an image built for a different public key;
- a package whose header does not match its image.

If no `--key-file` or `--key-stdin` is given, `sign` reads `EM_OTA_SIGNING_KEY`. That is for CI
only.
