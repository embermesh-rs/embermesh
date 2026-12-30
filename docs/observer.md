# Observer

The observer is a listen-only node. It hears LoRa packets on the mesh and publishes each one as
JSON to an MQTT broker over WiFi. It never transmits. Its output is compatible with ZephCore's
observer, so the same broker, map and tools work with either.

This page is for people who set up an observer and for contributors. The command list is in
[cli.md](cli.md#observer). The differences from ZephCore's observer are in
[differences.md](differences.md#observer).

## What you need

- An ESP32-S3 board with a LoRa radio: the Seeed XIAO ESP32-S3 + Wio-SX1262, the LilyGo T-Beam 1W,
  or one of these, marked Untested: RAK3112, Heltec V3, V4 or V4-R8, B&Q Station G2, LilyGo T-Beam
  Supreme.
- A WiFi network (WPA2-PSK or open) that can reach your MQTT broker. The node also asks
  `pool.ntp.org` for the time over UDP port 123.
- An MQTT broker. Plain MQTT or TLS 1.2 both work. For a broker with a password, use TLS.
- The radio settings (frequency, bandwidth, spreading factor, coding rate) of the mesh you want to
  hear. This page gives no values: use your local mesh's.

The observer image is about 1.0 MB, much larger than the other ESP32-S3 roles, because it carries
the WiFi driver, the TCP/IP stack and the TLS library. It has no BLE: there is no phone app and no
pairing.

The XIAO ESP32-S3 observer image is part of the release assets (so is the RAK3112 observer, marked Untested). To build one yourself instead (to update it later without
a cable, see [Update the firmware over the air](#update-the-firmware-over-the-air)):

```sh
cargo xtask build xiaos3 observer
cargo xtask flash xiaos3 observer --serial <MAC>
```

Without `EM_OTA_PUBKEY` this makes a dev build: after `start ota` it installs firmware from anyone on
your network. See [flashing.md](flashing.md#dev-builds-accept-updates-from-anyone).

`<MAC>` is the board's MAC address. See [flashing.md](flashing.md#esp32-s3-xiao-esp32-s3-and-rak3112)
for finding it, and for the backup a node that runs other firmware needs.

## Set it up

All setup is over the USB console: the chip's USB-Serial-JTAG port. Open it and press Enter. The
board prints a banner at boot and on `help`. With no program reading the port, the node drops its
output, so run `help` to see the banner again.

A reply looks like this:

```text
set wifi.ssid <ssid>
  -> wifi.ssid=<ssid> (reconnecting)
```

Set the network, the broker, the location code and the radio, in any order. Every value is saved
at once. Changes to `wifi.*` rejoin the network, and changes to `mqtt.*` reconnect to the broker.

```text
set wifi.ssid <ssid>
set wifi.psk <password>
set mqtt.host <broker host name>
set mqtt.port 8883
set mqtt.tls 2
set mqtt.user <user>
set mqtt.password <password>
set mqtt.iata <code>
set name <node name>
set lat <degrees>
set lon <degrees>
set freq <MHz>
set bw <index or kHz>
set sf <5-12>
set cr <5-8>
```

Then check:

```text
get wifi.status
  -> connected
get mqtt.status
  -> connected
```

Notes:

- **Secrets.** The characters of `set wifi.psk` and `set mqtt.password` echo as `*` as you type,
  and the reply shows `***`. No command reads either back. `get mqtt.user` and `get wifi.ssid` do
  show their values.
- **Open WiFi.** Send `set wifi.psk ` with nothing after the space. An empty PSK joins without
  authentication. A set PSK joins with WPA2-PSK.
- **Broker defaults.** A fresh node has port 8883 and `mqtt.tls 1`, and no host. With no host set,
  the node looks again every 10 seconds.
- **`mqtt.iata`.** A location code of letters and digits, at most 7 characters (for example an
  airport code). It goes into the topic. With none set, the topic uses `XXX`.
- **`name`.** A new node is named `Observer-` and 8 hex digits of its key. It publishes a
  self-advert only after you change the name (see [Self-advert](#self-advert)).
- **Radio.** The observer has no `set radio`. Use `set freq`, `set bw`, `set sf` and `set cr`;
  each applies at once. `get radio` shows them. There is nothing to open for transmit: the observer
  never transmits.
- **Console limits.** A line holds at most 255 characters; the rest are dropped. A reply is cut at
  255 bytes.

## TLS to the broker

`set mqtt.tls <0|1|2>` picks the mode. Any other nonzero number means 1.

| Mode | What it does | Use it when |
|---|---|---|
| 0 | Plain MQTT, no encryption | Never over an untrusted network. The password travels in clear |
| 1 | TLS, certificate not checked (the default, and ZephCore's behaviour) | Only on a network you trust. The link is encrypted but the broker is not authenticated: someone who can intercept the connection can read the MQTT password |
| 2 | TLS, certificate checked against a CA you paste | Always, when you can. Use it with a password |

Mode 2 needs the CA certificate of the broker's certificate chain. The node accepts the broker only
if its certificate chain ends at that CA and its certificate names the broker host you set with
`set mqtt.host`. The node has no wall clock in the TLS layer, so certificate dates are not checked.
TLS is always version 1.2.

If the broker's CA is wrong or missing, mode 2 fails to connect. The node retries with the
[backoff](#connection-and-retries) and `get mqtt.status` stays `disconnected`.

### Paste the CA

1. Send `set mqtt.ca begin`. This clears any stored CA at once.
2. Paste the PEM certificate, from `-----BEGIN CERTIFICATE-----` to `-----END CERTIFICATE-----`.
3. Send an empty line. The node checks the text, saves it and reconnects.

```text
set mqtt.ca begin
  -> mqtt.ca: paste the PEM certificate, then an empty line (ESC aborts)
-----BEGIN CERTIFICATE-----
...
-----END CERTIFICATE-----

  -> mqtt.ca=<n> bytes (saved, reconnecting)
```

- Lines may end in CR, LF, CRLF or a mix; a CRLF pair counts as one line end, so the empty
  line that ends the paste works from any terminal.
- ESC, Ctrl-C or a line `abort` during the paste aborts it and leaves no CA:
  `mqtt.ca paste aborted, CA cleared`.
- The CA is limited to 4096 bytes. A larger one is refused and the CA cleared.
- A paste that contains `PRIVATE KEY` is refused, never stored, and the CA cleared. A paste with no
  certificate, or a line inside a certificate that is not base64, is refused the same way.
- Only certificate blocks (`-----BEGIN CERTIFICATE-----` to `-----END CERTIFICATE-----`) and blank
  lines are taken. Any other text (a command typed into the paste by mistake, say) refuses the
  whole paste: `ERR mqtt.ca: text outside the certificate, CA cleared`.
- `get mqtt.ca` shows `(not set)` or the size in bytes. `set mqtt.ca clear` removes it.
- The CA is a certificate, not a secret. It is kept in `/repeater/obs_ca.pem`, and is written only
  when it changes.

Then `set mqtt.tls 2`.

## More brokers and login tokens

`help brokers` lists the commands. Besides the main broker above, the node runs up to 5 more
(`set mqttN.*`, N from 1; 6 brokers in all with PSRAM, 2 without). The repeater and room server
`_uplink` images have the same commands; there they apply at the next reboot, and their CA is
pasted the same way on the local console (`set mqtt.ca begin`, then `set mqtt.verify on` for the
main broker).

`set mqtt0.enable off` turns the main broker off while the others keep running (`on` is the
default; `get mqtt0.enable` reads it). The switch is kept in `/repeater/uplink_brokers`, which
ZephCore ignores, so a node moved back to ZephCore uses its main broker again. On the repeater and
room server, ZephCore's `uplink.enable` still turns the whole uplink on or off.

A broker can log in with a token instead of a password (`set mqttN.auth token`, or
`set mqtt.auth token` for the main one). The token is signed with the node's identity key, names
the broker's host (or `set mqttN.audience`), and is valid for one hour. The node signs one only
from a trusted clock (see [Clock](#clock)) and with `mqtt.iata` set.

Use token login over `wss` (or `tls`) with the certificate check on:

- A token is a bearer credential for its hour. Over plain `tcp` or `ws`, or over TLS without the
  check, anyone on the path, or a host posing as the broker, can read it and log in as this node
  until it expires. The node allows it, but the replies end with
  `; WARN token exposed: use tls or wss with verify on`, and `get mqttN.status` says `insecure`.
- A broker from 1 up that turns to `tls` or `wss` checks the certificate unless you send
  `set mqttN.verify off` after it (the status then says `verify=off`). The main broker keeps
  ZephCore's `mqtt.tls` byte: 1 does not check, 2 (`set mqtt.verify on`) does.
- The audience stops a token from being used at another broker only if that broker checks it. A
  broker that ignores the audience accepts a token meant for any other.
- The identity key that signs tokens is the node's mesh key. On the companion and the KISS modem,
  which have no uplink, a connected app or host can already have that key sign arbitrary data, as
  upstream MeshCore allows; treat whoever controls them as able to make tokens for the node.
- A remote admin (a command over the mesh) cannot change a broker's audience, login mode,
  transport or turn its check off: those answer `ERR local console only`. A remote host change
  clears the broker's audience, so the next token names the new host.

## What it publishes

Topics are `meshcore/<IATA>/<PUBKEY>/packets` and `meshcore/<IATA>/<PUBKEY>/status`. `<IATA>` is
your `mqtt.iata` or `XXX`. `<PUBKEY>` is the node's public key, 64 upper-case hex digits
(`get public.key`).

Everything is QoS 0. The session is a clean session with a keepalive of 60 seconds. The client id
is the node name (at most 23 bytes), `-`, and the first 8 hex digits of the key, so two nodes with
one name do not push each other off a shared broker.

### Packets

Every reception is published on `.../packets`, once per copy heard. A flood packet that arrives
three times is three messages, each with its own SNR and RSSI. The observer does not filter
duplicates. All values are strings:

```json
{"type":"PACKET","origin":"Roof Observer","origin_id":"<64 hex>","timestamp":"2026-11-30T12:00:00.000000","direction":"rx","time":"12:00:00","date":"30/11/2026","len":"45","packet_type":"4","route":"F","payload_len":"43","raw":"<hex>","SNR":"9","RSSI":"-87","score":"1000","hash":"<16 hex>"}
```

| Field | Value |
|---|---|
| `origin`, `origin_id` | The observer's name and public key (not the packet's sender) |
| `timestamp`, `time`, `date` | The node's clock (UTC) when the packet arrived. `date` is `day/month/year`, not padded |
| `len` | Bytes of the raw frame |
| `packet_type` | The payload type number |
| `route` | `D` for direct, `F` for flood |
| `payload_len` | Bytes of the payload |
| `raw` | The whole frame, upper-case hex |
| `SNR`, `RSSI` | Whole numbers (dB, dBm), cut toward zero |
| `score` | The link score times 1000 |
| `hash` | The packet hash, 8 bytes in hex. TRACE packets use ZephCore's hash, which matches ZephCore and differs from upstream MeshCore's |

A message of 1024 bytes or more is dropped, never cut. The role counts dropped messages. Up to 8
messages wait in a queue for the broker. When the queue is full, new messages are dropped.

### Status

`.../status` carries the observer's state:

```json
{"status":"online","timestamp":"2026-11-30T12:00:00.000000","origin":"Roof Observer","origin_id":"<64 hex>","radio":"<freq>,<bw>,<sf>,<cr>","model":"XIAO ESP32-S3","firmware_version":"EmberMesh v1.19.0.1","client_version":"zephcoretomqtt/1.1","repeat":"off","stats":{"battery_mv":0,"uptime_secs":3600,"debug_flags":0,"queue_len":0,"noise_floor":-110,"tx_air_secs":0,"rx_air_secs":42,"recv_errors":0,"packets_recv":310,"packets_sent":0}}
```

`battery_mv`, `debug_flags`, `queue_len`, `tx_air_secs` and `packets_sent` are always 0, and `repeat`
is always `off`. They are there for tools that expect ZephCore's fields. `rx_air_secs` is the time
spent receiving, `packets_recv` the frames received with a good CRC and `recv_errors` the bad ones,
as in ZephCore 1.18.3 (CoreScope derives airtime and error rate from them).

The full message is published when the broker session comes up and every 300 seconds while it
stays up. Queued packets go out before it.

### Online and offline

Two small retained messages on `.../status` tell subscribers whether the observer is there:

- On connect the node publishes `{"status":"online","origin_id":"<key>"}`, retained (`<key>` is
  the node's public key, 64 upper-case hex digits; ZephCore sends `{"status":"online"}`).
- The broker holds a will: `{"status":"offline","origin_id":"<key>"}`, retained, sent if the node
  vanishes. A clean end of the session publishes the same offline message first.

A subscriber that connects later reads the last retained state at once.

### Self-advert

Once per broker connection the observer publishes one advert of itself on `.../packets`, so a map
that reads the feed can place it. It is not sent on the air. It is a signed zero-hop advert with
`route` `D`, `SNR`, `RSSI` and `score` 0, and `hash` of sixteen zeros.

It is published only when all of these hold:

- a position is set (`set lat`, `set lon`; either coordinate non-zero);
- the name does not start with `Observer-`: change it with `set name`;
- the clock was set by a trusted source (see [Clock](#clock)).

The advert's timestamp is the node's clock, but never later than the last trusted reading plus the
time since. A far-future timestamp in a signed advert would make other nodes reject this key's
later adverts.

## Clock

The observer stamps every message with its clock. The clock comes from:

- the board's retained clock, kept across a reboot;
- SNTP: a query to `pool.ntp.org` after each time the node gets a new network address. It waits
  up to 8 seconds and ignores a failed or implausible answer (the node logs it). After a failure
  it tries again 30 seconds later, then doubling up to 10 minutes, until one succeeds; it keeps
  asking on that schedule while a broker waits for a trusted clock to sign its token;
- with `set meshtimesync on`, signed adverts heard on the mesh (the same feature as on the other
  roles).

SNTP can set the clock forward or back, so a later reading corrects an earlier one. The request
carries a random nonce that the server must echo, and the answer must fall between March 2026 and
20 years after the firmware build. SNTP does not start the 7-day hold-off that mesh time sync waits
after a clock change.

The self-advert and login tokens are signed only with a trusted time: the retained clock or an
SNTP answer, never more than two years after the firmware build. An SNTP answer more than a day
away from the trusted time sets the clock but does not move the signed time, unless the mesh time
sync's consensus (signed adverts heard on the mesh) agrees with it. Until a trusted source has set
the clock, the observer sends no self-advert and no token.

## Connection and retries

- **WiFi.** After a failed first join the node waits 10 seconds, and after a join without an
  address 5 seconds, then joins again. It waits up to 30 seconds for an address. A link that was
  up and is lost (the access point goes away) is rejoined after short, then growing pauses: 1
  second three times, then 2, 4, 8, 16 and 32 seconds, then every 60 seconds until an address
  comes back. Failed joins during that outage keep growing the pause; the next loss starts short
  again. A join that never gets an address keeps growing the pauses too. A new SSID or PSK
  rejoins after 200 ms, and a failed join with it waits the plain 10 seconds again.
- **Receiver watchdog.** The radio service resets a stuck receiver (the SX1262's jammed AGC): after
  10 minutes without a frame, good or damaged, and 8 noise-floor samples in a row that read the
  same value (one sample every 15 seconds), and never while a frame is arriving. The reset
  restarts reception and counts as activity.
- **Temperature.** When the board's temperature has moved by 5 °C, the radio is recalibrated, as on
  the other roles. Reception pauses for a few hundredths of a second, never during a frame.
- **Broker.** A failed connect, refused connection or dropped session waits 5 seconds, then 10, 20,
  and so on up to 300 seconds. The wait restarts from 5 seconds once a session has proven itself:
  a PINGRESP to the node's own PINGREQ, or 60 seconds up. A broker that accepts and then drops the
  connection at once keeps backing off. A configuration change reconnects at once.
- **Presence.** The online status and the will are `{"status":"online","origin_id":"<key>"}` and
  `{"status":"offline","origin_id":"<key>"}`: the MeshCore broker refuses a message without
  `origin_id`.
- **Heap.** `get uplink.heap` shows the internal RAM free now (`internal`), the lowest of those
  samples so far (`min`), and the PSRAM free (`psram`), in bytes, sampled every 250 ms while the
  uplink runs. `min` is the lowest sampled value, so a dip shorter than 250 ms can be missed. With
  the PSRAM, the TLS sessions and broker buffers live there, so `internal` can stay the same for
  hours (and from one boot to the next) while `psram` moves.
- **Memory per TLS session.** A TLS or secure WebSocket broker session takes about 25 KiB of heap
  while it runs and about 33 KiB during its handshake (a plain session needs no TLS state). These are
  estimates: the 47 and 55 KiB measured with MbedTLS's default 16 KiB record buffers, less the
  22 KiB (calculated) that the 8 KiB in / 2 KiB out record buffers save. The sessions' heap
  is in the PSRAM where the board has it. A broker that sends a TLS record over 8 KiB cannot
  connect (in practice only a very large certificate chain). The node does not ask the
  broker for shorter records. `get uplink.heap` shows the real free heap.
- **Limits.** Connect (name lookup, TCP and TLS) 30 seconds, TLS handshake 12 seconds, CONNACK
  5 seconds, each write 10 seconds, PINGRESP 30 seconds. A PINGREQ goes out 45 seconds after the
  last packet sent, or 45 seconds after the last packet received, even while the node publishes;
  an unanswered one ends the session, so a broker that keeps the socket open but stops answering
  is found.
- If the queue is full when the session comes up, the connect-time status and self-advert are
  tried again every second. Queued packets are sent before them.
- `set name` changes the client id at the next reconnect. `set mqtt.iata` changes the topics and
  reconnects.

## Where the settings live

| File | What |
|---|---|
| `/repeater/obs_creds` | WiFi SSID and PSK, broker host, port, TLS mode, user, password, IATA code, latitude and longitude. A 404-byte file, the same layout as ZephCore's |
| `/repeater/obs_ca.pem` | The broker CA, if any |
| `/repeater/prefs.json`, `/repeater/_main.id` | Name, radio settings and the node's identity, as on a repeater |

If `obs_creds` cannot be read at boot (a device error, not a missing file), the node runs with
defaults in RAM and never writes them over the file. If it is missing or short, a fresh one is
written with port 8883 and TLS mode 1.

`erase` replies before it formats the volume, and the node reboots about 2 seconds later. It
removes the credentials too.

### Secrets and backups

The WiFi PSK and MQTT password are stored in `obs_creds` in plaintext, the same as ZephCore. A
`cargo xtask backup` of the node copies the whole flash, so the backup now holds them, with the
node's private key. Keep backup directories private and out of git, and change the passwords if a
backup leaks.

The firmware does not print the PSK or password to its logs. A hardware test checks this (see
[For contributors](#for-contributors)).

While it runs, each broker session keeps its settings (the broker password until it has logged
in, then wiped) and its TLS state in the heap, which on boards with PSRAM is mostly the external
PSRAM chip. The WiFi PSK stays with the WiFi task. Someone with physical access who can read the
PSRAM could find them, as they could read the flash.

## Update the firmware over the air

The observer takes signed `.ota` updates over your WiFi network. It has no hotspot and does not
reboot into a special mode.

```text
start ota
  -> Started: http://<observer address>/update
```

Open that address from a machine on the same network, choose the observer's `.ota` file, and upload
it. Or: `curl --data-binary @xiao_esp32s3_observer.ota http://<observer address>/upload`. After a
good upload the node reboots into the new image. `stop ota` closes the page; it also closes after
600 seconds without upload progress, or 1200 seconds after `start ota`. `start ota` and `stop ota`
are not listed in the `help` banner.

The page has no password and the network is whatever you joined, so anyone on that network can
reach it while it is open. They still cannot install an image that is not signed with the release
key, except on a dev build, which accepts unsigned images and says so in the reply. Open the page
only on a network you trust, and close it when done. Details, limits and refusals:
[ota.md](ota.md#observer).

Releases include the XIAO ESP32-S3 observer `.ota`. To update a node built from source, build one with
`EM_OTA_PUBKEY` set and sign it (see [building.md](building.md#ota-packages)).

## Move to or from an observer

- **From a ZephCore observer, in place.** Flash the observer image over it (with `--backup`, as
  for any node that runs other firmware). The node keeps its identity, name and, through the same
  `obs_creds` file, its WiFi and broker settings. If it used TLS mode 1, think about mode 2.
- **From an EmberMesh repeater, room server or sensor.** Flash the observer image. The identity and
  name are kept, because the observer uses the repeater's files. A node still named `Repeater`
  becomes `Observer-<8 hex digits>`. The other roles' files stay on the volume.
- **Back.** Flash the other role's image. The observer's files are ignored by other roles. To
  return to ZephCore, restore your backup of it.

## For contributors

The role is `embermesh/src/roles/observer/` (`mod.rs`, `cli.rs`, `json.rs`, `advert.rs`). The
credential file is `embermesh/src/uplink.rs`. The MQTT session, backoff and SNTP codec are in
`em-app/src/uplink/`, and the WiFi, TLS and SNTP tasks in `fw-esp/src/net/`. The image table rows
are `xiao_esp32s3_observer` and `rak3112_observer` (feature `wifi`) in `xtask/src/table.rs`. The
XIAO one is released (`OBSERVER_RELEASED` is true); the RAK3112 one is released too, marked Untested.

The hardware-in-the-loop scripts are in `fw-esp/tools/hil/observer/`:

| Script | What |
|---|---|
| `broker.sh` | `gen <dir>` writes a test CA, a second CA the board must refuse, a server certificate, a random MQTT password and a Mosquitto config. `dstart <dir>` runs Mosquitto in Docker (plain MQTT on 1883, TLS on 8883, no anonymous clients). `dstop`, `dlogs`, `sub` |
| `hil.sh` | Drives one board over its console: `creds`, `cmd`, `ca`, `watch`, `sub`, `leaks` |
| `obs_cli.py` | The console helper `hil.sh` calls |

The WiFi SSID and PSK come from an env file (`~/.config/embermesh/hil-wifi.env`, with
`EM_HIL_WIFI_SSID` and `EM_HIL_WIFI_PSK`; `EM_HIL_WIFI_ENV` names another path), never from the
command line. `hil.sh leaks` greps the captured logs for the PSK and the broker password and prints
only whether it found one. Address the board by MAC. The broker directory must be outside any git
work tree.
