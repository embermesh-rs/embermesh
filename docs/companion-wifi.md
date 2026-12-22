# Companion WiFi (XIAO ESP32-S3)

The XIAO ESP32-S3 companion can serve the phone app over your WiFi network. The node joins your
network as a station, and the app connects to it over TCP on port 5000. This runs at the same time
as Bluetooth and USB. A reply goes to the app that asked, and the other connected apps get a copy
when they have room, as with Bluetooth and USB together, except replies that carry a secret (see
[Security](#security)).

WiFi is part of the normal `xiao_esp32s3_companion` image. There is no separate image. It stays off
until you set a network name (SSID). Only these ESP32-S3 companions have it: the XIAO ESP32-S3, and,
marked Untested, the RAK3112 (`rak3112_companion`), the Heltec V4-R8 (`heltec_v4r8_companion`),
the LilyGo T-Beam 1W (`lilygo_tbeam_1w_companion`) and the B&Q Station G2 (`station_g2_companion`).
No other board has a companion WiFi.

Read [Security](#security) before you turn it on.

## What you need

- One of the boards above, running its companion image. The image needs PSRAM, which each of
  these boards has. On a board without PSRAM the companion cannot start.
- A 2.4 GHz WiFi network you trust, with DHCP.
- An app that connects to a companion by IP address and port (the same TCP mode as upstream
  MeshCore's WiFi companion).
- The USB console, or the app's CLI over Bluetooth or USB, to enter the settings.

## Set it up

Type these in the USB console or in the app's CLI (over Bluetooth or USB). Replace the values with
your own.

```
set wifi.ssid <your network name>
  -> > wifi.ssid is now <your network name> (set wifi.pwd too, then reboot)
set wifi.pwd <your network password>
  -> > wifi.pwd updated (reboot to apply)
set wifi.enabled 1
  -> > wifi.enabled is now 1 (reboot to apply)
reboot
```

`wifi.enabled` is already 1 on a companion, so `set wifi.enabled 1` only matters if you turned it
off. The settings apply at the next boot. The USB console shows `*` for each character of the
password as you type it.

After the reboot, check the connection:

```
get wifi.status
  -> > connected
get wifi.ip
  -> > 192.0.2.10
```

`get wifi.status` replies `> disconnected` until the node has an address from your router, and
`get wifi.ip` replies `> (not connected)`. Joining can take several seconds. If the join fails, the
node retries (10 seconds after a failed join; after a lost link 1 second three times, then
2, 4, 8, 16 and 32 seconds, then every 60 seconds).

Then, in the app, add a connection by network address: the IP address from `get wifi.ip`, port
`5000`. Give your router's DHCP a fixed address for the node, so the address does not change.

### Other settings

| Command | Effect |
|---|---|
| `get wifi.ssid` | The network name, or `> (not set)` |
| `get wifi.enabled` | `> 1` or `> 0` |
| `set wifi.enabled 0` | WiFi stays off at the next boot, even with an SSID set |
| `set wifi.clear` | Clears the SSID and the password (`> wifi config cleared (reboot to apply)`) |
| `get wifi.pwd` | The password, over USB and Bluetooth only. Over WiFi: `> Err - not available over WiFi`. Never to a remote contact |

An empty SSID or `wifi.enabled 0` leaves the WiFi radio off. If the WiFi cannot start or join,
Bluetooth and USB carry on as before.

## How it behaves

- **One app at a time.** While an app is connected, a second connection is not accepted.
- **Dead connections free up.** The node sends a keep-alive every 10 seconds. A client that has
  not answered anything for 30 seconds is dropped, so an app that went away without closing frees
  the port within about 30 seconds. ZephCore has no keep-alive.
- **A client that stops reading never holds up Bluetooth and USB.** Messages that find the TCP
  queue full are dropped for that client only. If the queue stays full for 2 seconds, or a
  message cannot be sent for 2 seconds, the node closes the connection.
- **A frame that is too large closes the connection.**
- **Losing WiFi drops the client.** Bluetooth and USB are not affected.
- **Replies go to the app that asked.** As in ZephCore 1.19, a reply goes to the app whose command
  it answers (USB, Bluetooth or TCP), and the other connected apps get a copy when they have room
  at that moment; a copy never waits. The contact list goes only to the app that asked for it,
  even if another app sends a command meanwhile, and stops if that app disconnects. Pushes (new
  messages, adverts) go to every connected app. Replies that hold secrets (keys, the WiFi
  password, the Bluetooth PIN, signatures) go only to the app that asked, and never to TCP (see
  Security).
- **An app that asks and then stops reading holds up the others.** As in ZephCore, its reply waits
  for it, and no app's commands are answered until it reads or disconnects. This can happen with
  a program that keeps the USB port open without reading; close it or unplug USB. A TCP client
  cannot cause it: a full TCP queue drops frames and closes the client after 2 seconds.
- **The node answers ping.** If ping works but port 5000 does not, check the network: client
  isolation on the access point, or a firewall between VLANs, can drop the node's replies.

## Security

**The TCP port has no authentication.** This is the same as upstream MeshCore and ZephCore. Anyone
on the same network who can reach the node's address on port 5000 can connect as the app.

Use companion WiFi only on a network you trust. Do not use it on a shared, public or guest network,
and do not forward port 5000 to the internet.

### What a TCP client cannot do

Over a TCP connection, the node refuses what would give away your keys, the WiFi password or the
Bluetooth PIN, or grant someone powers over the node:

| Over TCP | Reply |
|---|---|
| App command `CMD_EXPORT_PRIVATE_KEY` | `RESP_CODE_DISABLED`, as on a build without key export |
| App command `CMD_IMPORT_PRIVATE_KEY` | `RESP_CODE_DISABLED` |
| App commands `CMD_SIGN_START`, `CMD_SIGN_DATA`, `CMD_SIGN_FINISH` (signing with the node's key) | `RESP_CODE_DISABLED` |
| App command `CMD_SET_DEVICE_PIN` | `RESP_CODE_DISABLED` |
| App command `CMD_DEVICE_QUERY` | Answered, with the Bluetooth PIN reported as 0 |
| Adding or updating a contact with the remote-CLI permission | The permission is not granted: a new contact gets it off, an existing one keeps what it had |
| The app CLI's `get prv.key` and `set prv.key` | Answered as if not built in (`??: prv.key`, `unknown config: prv.key`) |
| The app CLI's `get wifi.pwd` | `> Err - not available over WiFi` |
| The app CLI's `set find.allow` | `Err - not available over WiFi` |
| App command `CMD_FACTORY_RESET` | `RESP_CODE_DISABLED` (a reset brings back the default Bluetooth PIN and erases the bonds) |
| The app CLI's `erase` | `Err - not available over WiFi` |

Replies that carry a secret never go to a TCP client, even when you ask over Bluetooth or USB
while a TCP client is connected: the private key export, `get prv.key` and `get wifi.pwd` go only
to Bluetooth and USB. A CLI command sent to the node's own contact in the app (the v-contact) that
would reply with the key or the WiFi password replies `Err - not available over WiFi`, because that
reply becomes a message any connected app can read. Use the app's CLI or the USB console for those.

A contact on the mesh never reads the WiFi password: `get wifi.pwd` is not among the commands a
remote contact may run, whatever its permission.

Bluetooth and USB are otherwise unchanged: they still serve all of the above, as ZephCore does.

### What a TCP client can still do

Everything else the app can do. Someone on your network can, without a password:

- read your contacts, messages and channels. `CMD_GET_CHANNEL` returns the channel secrets (PSKs) in
  clear, as upstream does;
- send messages and raw packets as your node;
- act as your node's identity on the mesh: log in to repeaters and room servers that trust your
  node's key and run admin commands there. No password is needed once their access list holds your
  key. The client also sees the replies to your own remote-admin sessions;
- reboot the node, and repoint `wifi.ssid` and `wifi.pwd` (it cannot read the password) so the node
  joins another network after a reboot, as well as change the radio settings;
- see the replies your other apps get over Bluetooth and USB (except the secrets above);
- disturb the Bluetooth app: each `CMD_APP_START` over TCP restarts the contact sync and the
  message-wait state, so repeated ones can disrupt the app's sync (they do not touch a signing
  session or a held v-contact confirmation);
- hold the one connection slot as long as it answers keep-alives, so your app cannot connect.

The WiFi password is stored in plain text in `prefs.json`, as in upstream and ZephCore. A
[backup](flashing.md) of the node holds it. Treat the backup like a private key and keep it out of
version control. `set wifi.clear` removes the password from the node, but not from backups you already
made.

## Updating firmware

OTA is unchanged. `start ota` reboots the node into the OTA mode, which turns Bluetooth and the
WiFi station off and opens the separate `EmberMesh-OTA` hotspot. See
[ota.md](ota.md#esp32-s3-boards-wifi-hotspot). After the update the node reboots and joins your
network again.

## Differences from ZephCore

See [differences.md](differences.md#companion-wifi).
