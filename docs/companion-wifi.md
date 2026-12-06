# Companion WiFi (XIAO ESP32-S3)

The XIAO ESP32-S3 companion can serve the phone app over your WiFi network. The node joins your
network as a station, and the app connects to it over TCP on port 5000. This runs at the same time
as Bluetooth and USB. Every connected link gets every reply, as it does with Bluetooth and USB
together.

WiFi is part of the normal `xiao_esp32s3_companion` image. There is no separate image. It stays off
until you set a network name (SSID). Only the XIAO ESP32-S3 has it: no other board has a companion
WiFi.

Read [Security](#security) before you turn it on.

## What you need

- A XIAO ESP32-S3 with PSRAM, running the companion image. The image needs PSRAM: the XIAO
  ESP32-S3 has it. On a board without PSRAM the companion cannot start.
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
node retries (10 seconds after a failed join, 5 seconds after a drop).

Then, in the app, add a connection by network address: the IP address from `get wifi.ip`, port
`5000`. Give your router's DHCP a fixed address for the node, so the address does not change.

### Other settings

| Command | Effect |
|---|---|
| `get wifi.ssid` | The network name, or `> (not set)` |
| `get wifi.enabled` | `> 1` or `> 0` |
| `set wifi.enabled 0` | WiFi stays off at the next boot, even with an SSID set |
| `set wifi.clear` | Clears the SSID and the password (`> wifi config cleared (reboot to apply)`) |
| `get wifi.pwd` | The password, over USB and Bluetooth only. Over WiFi: `> Err - not available over WiFi` |

An empty SSID or `wifi.enabled 0` leaves the WiFi radio off. If the WiFi cannot start or join,
Bluetooth and USB carry on as before.

## How it behaves

- **One app at a time.** While an app is connected, a second connection is not accepted.
- **Dead connections free up.** The node sends a keep-alive every 10 seconds. A client that has
  not answered anything for 30 seconds is dropped, so an app that went away without closing frees
  the port within about 30 seconds. ZephCore has no keep-alive.
- **A client that stops reading is dropped.** If a message cannot be sent for 2 seconds, the node
  closes the connection, so Bluetooth and USB are not held up.
- **A frame that is too large closes the connection.**
- **Losing WiFi drops the client.** Bluetooth and USB are not affected.

## Security

**The TCP port has no authentication.** This is the same as upstream MeshCore and ZephCore. Anyone
on the same network who can reach the node's address on port 5000 can connect as the app: they can
read your messages and contacts, and send messages as you. They can also hold the one connection
slot, so your app cannot connect.

Use companion WiFi only on a network you trust. Do not use it on a shared, public or guest network,
and do not forward port 5000 to the internet.

Over a TCP connection, the node refuses what would give away your keys:

| Over TCP | Reply |
|---|---|
| App command `CMD_EXPORT_PRIVATE_KEY` | `RESP_CODE_DISABLED`, as on a build without key export |
| App command `CMD_IMPORT_PRIVATE_KEY` | `RESP_CODE_DISABLED` |
| The app CLI's `get prv.key` and `set prv.key` | Answered as if not built in (`??: prv.key`, `unknown config: prv.key`) |
| The app CLI's `get wifi.pwd` | `> Err - not available over WiFi` |

Bluetooth and USB are unchanged: they still serve all of these, as ZephCore does. To export or
import the key, or read the WiFi password, use USB or Bluetooth.

Other app commands still work over TCP, including `set wifi.pwd` and the rest of the app CLI.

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
