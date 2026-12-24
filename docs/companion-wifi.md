# Companion WiFi (XIAO ESP32-S3)

The XIAO ESP32-S3 companion can serve the phone app over your WiFi network. The node joins your
network as a station, and the app connects to it over TCP on port 5000. This runs at the same time
as Bluetooth and USB. A reply goes to the app that asked, and the other connected apps get a copy
when they have room, as with Bluetooth and USB together, except replies that carry a secret (see
[Security](#security)).

WiFi is part of the normal `xiao_esp32s3_companion` image. There is no separate image. It stays off
until you set a network name (SSID). Only these ESP32-S3 companions have it: the XIAO ESP32-S3, the
LilyGo T-Beam 1W (`lilygo_tbeam_1w_companion`), and, marked Untested, the RAK3112
(`rak3112_companion`), the Heltec V4-R8 (`heltec_v4r8_companion`) and the B&Q Station G2
(`station_g2_companion`).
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
| `get wifi.keyexport` | `> 1` or `> 0` (the default): whether an app connected over WiFi may export the node's private key |
| `set wifi.keyexport 1` | Allows it, at once, with no reboot. After a WiFi setting changed: `Err - WiFi settings changed, reboot first`. Read [Apps that need the private key](#apps-that-need-the-private-key) first. Works from the USB console and from the app's CLI over USB or Bluetooth. Over WiFi: `Err - not available over WiFi`. Never from a remote contact |
| `set wifi.keyexport 0` | Refuses it again, at once |
| `set wifi.clear` | Clears the SSID and the password (`> wifi config cleared (reboot to apply)`) |
| `get wifi.pwd` | The password, over USB and Bluetooth only. Over WiFi: `> Err - not available over WiFi`. Never to a remote contact |

An empty SSID or `wifi.enabled 0` leaves the WiFi radio off. If the WiFi cannot start or join,
Bluetooth and USB carry on as before.

## Apps that need the private key

Some apps, for example RemoteTerm, sign their login to a community MQTT broker with the node's
private key. They read the key from the node with the app command `CMD_EXPORT_PRIVATE_KEY`. Over
WiFi the node refuses that command by default, so such an app cannot upload while it is connected
over WiFi.

**Over USB or Bluetooth you need no setting.** The node gives the key to an app connected that way.
If your app can use USB or Bluetooth, prefer that and leave this setting off.

To allow it over WiFi, type this in the USB console, or in the app's CLI over USB or Bluetooth:

```
set wifi.keyexport 1
  -> > wifi.keyexport is now 1. Warning: anyone who can reach the WiFi port can copy the private key. Network: <your network name>
```

"Network" is the network the node is set to use since its last reboot. If it is not yours, turn the
setting off at once.

If a WiFi setting changed since the last reboot, by you or by anyone else, the node refuses with
`Err - WiFi settings changed, reboot first`. It is still on its old network until the reboot, and the
key would open there. Check `get wifi.ssid`, reboot, then turn the setting on.

It works at once, with no reboot. Then connect the app again, or have it ask for the key again.

Know the risk before you turn it on:

- The port has no password. Anyone who can reach port 5000 can copy the key, not only your app.
- Whoever has the key can act as your node. They can also read what they captured from the mesh:
  direct messages to and from the node, and the passwords it used to log in to repeaters and room
  servers. Turning the setting off does not take back a key that was copied.
- The key crosses the network unencrypted, so someone who can watch the traffic can copy it too.

Turn it off when you do not need it any more: `set wifi.keyexport 0`. The node refuses the export at
once and then saves the setting, as it does every setting. If it loses power before the save succeeds,
the setting is on again after the restart: check with `get wifi.keyexport`.

If you think someone copied the key, a new identity alone is not enough, because it protects only
what comes after it:

1. Turn `wifi.keyexport` off.
2. Give the node a new identity.
3. Remove the old key from the access list of every repeater and room server that has it, and change
   the passwords you used from this node.
4. Tell your contacts to delete the old contact.

The node turns the setting off by itself when a remote contact, or an app connected over WiFi, changes
`wifi.ssid`, `wifi.pwd` or `wifi.enabled`, or runs `set wifi.clear`. Otherwise they could move the node to a network of their
choice and copy the key there. The reply does not mention it. Your own changes over USB or Bluetooth
keep the setting as it is.

The setting opens the key export only. Everything else in the table under
[What a TCP client cannot do](#what-a-tcp-client-cannot-do) stays refused. The setting is kept
across reboots, and a node that never had it set has it off.

## How it behaves

- **One app at a time.** While an app is connected and sending, a second connection is not
  accepted.
- **A quiet app can be replaced from the same address.** Some apps open a new connection without
  closing the old one, which their computer then keeps alive. So once the connected app has sent
  nothing for 30 seconds, a new connection from the same IP address takes its place. A connection
  from another address is closed at once. Keep-alive answers do not count as sending. This also means
  that an app that only listens for 30 seconds can be replaced by another app on the same computer
  (or behind the same NAT address). ZephCore never replaces a connected app.
- **Dead connections free up.** The node sends a keep-alive every 10 seconds. A client that has
  not answered anything for 30 seconds is dropped, so an app that went away without closing frees
  the port within about 30 seconds. ZephCore has no keep-alive.
- **A client that stops reading never holds up Bluetooth and USB.** Replies and pushes that find the
  TCP queue full are dropped for that client only. A stored message is not lost this way: the node
  keeps it, and the client gets it when it asks again. If the client asks for the next message while
  the last one still waits in the node, the request waits too, with everything the client sent after
  it. If the queue stays full for 10 seconds, or a message cannot be sent for 10 seconds, the node
  closes the connection. A few lost WiFi packets can hold it up for some seconds; that does not end
  the connection.
- **A message can still be lost when the connection breaks.** Once the node has given a message to
  its network stack, it cannot tell whether the app got it. If the app then asks for the next one
  and the connection breaks before the message arrives, that message is gone. An app that waits for
  each message before it asks for the next one does not lose any this way.
- **A frame that is too large closes the connection.**
- **Losing WiFi drops the client.** Bluetooth and USB are not affected.
- **Replies go to the app that asked.** As in ZephCore 1.19, a reply goes to the app whose command
  it answers (USB, Bluetooth or TCP), and the other connected apps get a copy when they have room
  at that moment; a copy never waits. The contact list goes only to the app that asked for it,
  even if another app sends a command meanwhile, and stops if that app disconnects. Pushes (new
  messages, adverts) go to every connected app. Replies that hold secrets (keys, the WiFi
  password, the Bluetooth PIN, signatures) go only to the app that asked, and never to TCP (see
  Security). The one exception is the private key a TCP app asks for with `wifi.keyexport` on.
- **An app that asks and then stops reading holds up the others.** As in ZephCore, its reply waits
  for it, and no app's commands are answered until it reads or disconnects. This can happen with
  a program that keeps the USB port open without reading; close it or unplug USB. A TCP client
  cannot cause it: a full TCP queue drops frames and closes the client after 10 seconds. Only the
  contact list waits for room in that queue, so a long list arrives whole.
- **It sends small packets.** A weak WiFi link loses large packets first, and a long contact list
  could then stall until the app gave up. The node sends no IP packet longer than 576 bytes, so it
  does not answer a ping with more than 548 bytes of data. A signal of about -76 dBm is weak: if
  the list still fails, bring the node and the access point closer together.
- **The node answers ping.** If ping works but port 5000 does not, check the network: client
  isolation on the access point, or a firewall between VLANs, can drop the node's replies.

## Security

**The TCP port has no authentication.** This is the same as upstream MeshCore and ZephCore. Anyone
on the same network who can reach the node's address on port 5000 can connect as the app.

Use companion WiFi only on a network you trust. Do not use it on a shared, public or guest network,
and do not forward port 5000 to the internet.

### What a TCP client cannot do

Over a TCP connection, the node refuses what would give away your keys, the WiFi password or the
Bluetooth PIN, grant someone powers over the node, or leave it switched off:

| Over TCP | Reply |
|---|---|
| App command `CMD_EXPORT_PRIVATE_KEY` | `RESP_CODE_DISABLED`, as on a build without key export. With [`wifi.keyexport`](#apps-that-need-the-private-key) on: the private key |
| App command `CMD_IMPORT_PRIVATE_KEY` | `RESP_CODE_DISABLED` |
| App commands `CMD_SIGN_START`, `CMD_SIGN_DATA`, `CMD_SIGN_FINISH` (signing with the node's key) | `RESP_CODE_DISABLED` |
| App command `CMD_SET_DEVICE_PIN` | `RESP_CODE_DISABLED` |
| App command `CMD_DEVICE_QUERY` | Answered, with the Bluetooth PIN reported as 0 |
| Adding or updating a contact with the remote-CLI permission | The permission is not granted: a new contact gets it off, an existing one keeps what it had |
| The app CLI's `get prv.key` and `set prv.key` | Answered as if not built in (`??: prv.key`, `unknown config: prv.key`) |
| The app CLI's `get wifi.pwd` | `> Err - not available over WiFi` |
| The app CLI's `set find.allow` | `Err - not available over WiFi` |
| The app CLI's `set wifi.keyexport` | `Err - not available over WiFi`, also as a message to the v-contact |
| App command `CMD_FACTORY_RESET` | `RESP_CODE_DISABLED` (a reset brings back the default Bluetooth PIN and erases the bonds) |
| The app CLI's `erase` | `Err - not available over WiFi` |
| The app CLI's `start dfu`, `poweroff` and `shutdown` | `Err - not available over WiFi, use USB or Bluetooth`, also as a message to the v-contact. After these someone may have to go to the node to start it again |

A secret you ask for over Bluetooth or USB never goes to a TCP client that is connected at the same
time, whatever `wifi.keyexport` says: the private key export, `get prv.key` and `get wifi.pwd` go
only to the app that asked. A key that a TCP client asked for with `wifi.keyexport` on goes to that
client only. A CLI command sent to the node's own contact in the app (the v-contact) that
would reply with the key or the WiFi password replies `Err - not available over WiFi`, because that
reply becomes a message any connected app can read. Use the app's CLI or the USB console for those.

A contact on the mesh never reads the WiFi password: `get wifi.pwd` is not among the commands a
remote contact may run, whatever its permission. The same holds for `get wifi.keyexport` and
`set wifi.keyexport`.

Bluetooth and USB are otherwise unchanged: they still serve all of the above, as ZephCore does.

### What a TCP client can still do

Everything else the app can do. Someone on your network can, without a password:

- copy the node's private key, if you turned `wifi.keyexport` on (see
  [Apps that need the private key](#apps-that-need-the-private-key));
- read your contacts, messages and channels. `CMD_GET_CHANNEL` returns the channel secrets (PSKs) in
  clear, as upstream does;
- send messages and raw packets as your node;
- act as your node's identity on the mesh: log in to repeaters and room servers that trust your
  node's key and run admin commands there. No password is needed once their access list holds your
  key. The client also sees the replies to your own remote-admin sessions;
- reboot the node or put it in its update mode (`start ota`), but not power it off or put it in its
  flashing mode (`start dfu`);
- repoint `wifi.ssid` and `wifi.pwd` (it cannot read the password) so the node joins another network
  after a reboot, and change the radio settings;
- see the replies your other apps get over Bluetooth and USB (except the secrets above);
- disturb the Bluetooth app: each `CMD_APP_START` over TCP restarts the contact sync and the
  message-wait state, so repeated ones can disrupt the app's sync (they do not touch a signing
  session or a held v-contact confirmation);
- hold the one connection slot as long as it answers keep-alives, so your app cannot connect from
  another address;
- take the slot of an app that has been quiet for 30 seconds by using its IP address (an address is
  not a proof of identity), or keep a forgotten connection from being replaced by opening
  connections it never completes.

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
