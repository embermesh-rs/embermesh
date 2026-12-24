# Repeater bridges

A bridge joins two repeaters that are out of radio range of each other. It copies mesh packets from
one repeater to the other over a wire (a serial cable) or over ESP-NOW (a short-range 2.4 GHz link
of the ESP32-S3), and the other repeater sends them on over LoRa.

Bridges exist on the repeater only. They are separate firmware images (a "bridge image"); the
other images have no bridge. This page is for someone who wants to set up a pair of bridged
repeaters. How the bridge differs from MeshCore's is in
[differences.md](differences.md#repeater-bridges).

The bridge images are enabled in the image table (`BRIDGE_RELEASED` in `xtask/src/table.rs`) but not yet collected into releases; build them yourself. The bridge images passed
hardware tests with two bridged repeaters, interop tests with stock upstream MeshCore 1.18.0 bridge
nodes (ESP-NOW and RS232, both directions) and a soak of about 20 hours.

To build a bridge image yourself, see [Get a bridge image](#get-a-bridge-image).

## What a bridge does

- A packet the repeater sends over LoRa (or hears, see `bridge.source`) is also sent over the
  bridge link.
- A packet that arrives over the link is put into the mesh as if the radio had heard it, after
  `bridge.delay` milliseconds. The repeater then forwards it by its normal rules.
- A packet that came in over the bridge is not sent back over it, and a packet that went out is
  not taken in again.

The link carries raw mesh packets only. It does not carry the CLI or any other traffic.

## The two kinds

| Image | Link | Boards |
|---|---|---|
| `repeater-bridge-rs232` | A 3.3 V serial (UART) cable between two nodes | XIAO nRF52840, RAK3401 + RAK13302, XIAO ESP32-S3, RAK3112, LilyGo T-Beam 1W |
| `repeater-bridge-espnow` | ESP-NOW broadcast on one WiFi channel | XIAO ESP32-S3, RAK3112, LilyGo T-Beam 1W, B&Q Station G2 |

The RAK3112 and Station G2 are untested boards: their images are marked Untested. The LilyGo T-Beam
1W is released, tested as a companion only: its bridge images are not confirmed on hardware.

`get bridge.type` tells you which image a node runs: `rs232` or `espnow`.

## RS232 bridge: wiring

The port is 8N1 (8 data bits, no parity, 1 stop bit, no flow control). The default speed is 115200
baud.

Connect the two nodes like this:

| Node A | Node B |
|---|---|
| TX | RX |
| RX | TX |
| GND | GND |

- **Cross TX to RX**: A's TX goes to B's RX, and B's TX to A's RX.
- **Share ground**: always connect GND between the two boards.
- **3.3 V TTL only.** The pins are 3.3 V logic, not RS-232 levels. Do not connect them to a real
  RS-232 port (which swings to about +/-12 V). To reach a real RS-232 line, put a level converter
  such as a MAX3232 between the board and the line.
- Do not connect the boards' power pins to each other.

Pins per board:

| Board | TX pin | RX pin | Where |
|---|---|---|---|
| Seeed XIAO nRF52840 | P1.11 | P1.12 | The XIAO's UART pins, D6 (TX) and D7 (RX) |
| RAK3401 + RAK13302 | P0.16 | P0.15 | The WisBlock UART (the one ZephCore gives to a GPS module) |
| Seeed XIAO ESP32-S3 | GPIO43 | GPIO44 | D6 (TX) and D7 (RX) |
| RAK3112 | GPIO43 | GPIO44 | The WisBlock UART |

The two ends need the same `bridge.baud`. Use a standard speed (9600, 19200, 38400, 57600 or
115200) when one end is an nRF52840 and the other an ESP32-S3: the nRF52840 rounds any other value
up to its next standard rate, the ESP32-S3 runs it as given.

The RAK3112's bridge pins differ from MeshCore's `RAK_3112_repeater_bridge_rs232` build, which uses
pins that are the radio's SPI lines on that board. See [differences.md](differences.md#repeater-bridges).

## ESP-NOW bridge: setup

Two ESP-NOW bridge nodes in WiFi range of each other link up when they have the same channel and
the same secret. There is no pairing and no wiring.

On both nodes:

```text
set bridge.secret <your-own-secret>
set bridge.channel 6
```

The node restarts the link at once. `set bridge.channel` takes 1 to 14 and the default is 1; pick
a channel and use the same one on both nodes. (Channel 6 above is an example, not a
recommendation.)

## Commands

These work on the bridge images only. Send them from the USB serial console, or as admin over the
mesh, like any repeater command ([cli.md](cli.md#how-to-send-commands)). A change is saved at once.

| Command | Reply | Default |
|---|---|---|
| `get bridge.type` | `> rs232` or `> espnow` | the image's kind |
| `get bridge.enabled`, `set bridge.enabled <on\|off>` | `> on` or `> off`; `OK` | `on` |
| `get bridge.delay`, `set bridge.delay <0-10000>` | `> <ms>`; `OK`, or `Error: delay must be between 0-10000 ms` | `500` |
| `get bridge.source`, `set bridge.source <rx\|tx>` | `> logTx` or `> logRx`; `OK` | `logTx` |
| `get bridge.baud`, `set bridge.baud <9600-115200>` | RS232 images only. `> <baud>`; `OK`, or `Error: baud rate must be between 9600-115200` | `115200` |
| `get bridge.channel`, `set bridge.channel <1-14>` | ESP-NOW images only. `> <n>`; `OK`, or `Error: channel must be between 1-14` | `1` |
| `get bridge.secret`, `set bridge.secret <text>` | ESP-NOW images only. `> <secret>`; `OK` | `LVSITANOS` |

Notes:

- `bridge.enabled` is on by default, so a fresh bridge image starts its link at boot.
  `set bridge.enabled` takes anything that starts with `on` as on; any other word is off.
- `bridge.source` chooses which packets go out over the link. `tx` (`logTx`) sends the packets this
  repeater transmits. `rx` (`logRx`) sends the packets it receives. Any word that does not start
  with `rx` is `tx`.
- `bridge.delay` is how long a packet from the link waits before it goes into the mesh. Use it to
  give the radio side time to hear the same packet first.
- `bridge.secret` keeps at most 15 characters. `get bridge.secret` shows it in plain text to
  anyone who can run `get` commands, including a remote admin.
- Changing `bridge.baud`, `bridge.channel` or `bridge.secret` restarts the link when it is on.
- Keys match on their start, as in MeshCore: `get bridge.delayed` answers as `get bridge.delay`.
- On the images without a bridge (all the others) and for a key of the other kind (`bridge.baud`
  on an ESP-NOW image, `bridge.channel` or `bridge.secret` on an RS232 image) the commands get the
  usual unknown-key replies, as ZephCore's: `??: bridge.type` and `unknown config: ...`.

## Working with upstream MeshCore bridge nodes

The link uses MeshCore's own frames, settings and replies, so an EmberMesh bridge node and a
MeshCore repeater bridge node talk to each other. Set the same:

- RS232: `bridge.baud` on both ends.
- ESP-NOW: `bridge.channel` and `bridge.secret` on both ends.

An EmberMesh repeater reports the bridge in its status the way MeshCore's does, so apps that read
it show a bridge.

The hardware interop test is not done yet (see the top of this page). Treat a mixed pair as
untested until the images are released.

## Security

- **ESP-NOW is open to anyone in WiFi range.** Anyone who can transmit on your channel and knows
  your secret can inject packets into your mesh.
- **The secret is not encryption.** The ESP-NOW frames are XOR-ed with the secret. That only keeps
  two bridge networks apart. It does not hide the packets (mesh packets are encrypted by the mesh
  anyway) and does not authenticate the sender.
- **The default secret is public.** `LVSITANOS` is MeshCore's default. Change it on every node of
  the bridge. While an ESP-NOW bridge runs with the default, the boot console prints
  `WARNING: the ESP-NOW bridge uses the default secret; change it with: set bridge.secret <new>`.
  The bridge still starts.
- **An empty secret means no XOR at all.** Do not do that.
- **Injection is limited.** A packet from the link is dropped, and counted, while fewer than half
  of the repeater's packet pool is free (16 of 32), and above 8 packets a second after a burst of
  8. A flood over the link cannot starve the radio or the repeater's own traffic. Normal mesh
  traffic is far below these limits.
- A packet from the link must also parse as a valid packet and be new to the bridge; others are
  dropped.

An RS232 cable is not reachable from the air, but anything wired to it can inject packets.

## Limits

- **No ESP-NOW with the MQTT uplink.** The ESP-NOW image and the `repeater-uplink` image both
  need the WiFi radio, so they cannot be one image. The RS232 bridge image has no uplink either.
- **OTA mode does not run the bridge.** While the ESP32-S3 serves its OTA hotspot, the bridge is
  off. It starts again at the next boot.
- **Turning ESP-NOW on at run time can stall the radio for about 60 ms.** At boot the bridge starts
  before the LoRa radio, so there is no effect. But `set bridge.enabled on` on a running node (or a
  restart after the radio refused a channel) does the first WiFi start while the LoRa radio is
  listening, and a packet that arrives in that time can be missed. Set `bridge.enabled` before you
  put the node into service, or reboot after a change.
- **Channel 14 is refused by the WiFi radio** in its default country. The CLI accepts it, but the
  bridge logs the refusal and stays stopped until the next `bridge.*` change. Use 1 to 13.
- **ESP-NOW carries packets up to 246 bytes.** A longer packet is dropped on the sending side.
- **A running bridge keeps the node awake** by the repeater's rule, but no EmberMesh image sleeps
  between radio events yet, so this has no effect today.
- The bridge images have no `gps` and no uplink.

## Get a bridge image

Bridge images are not yet collected into the release assets, so build one yourself with
`cargo xtask`. The names are the board and the role:

```sh
cargo xtask build xiao repeater-bridge-rs232
cargo xtask build rak repeater-bridge-rs232
cargo xtask build xiaos3 repeater-bridge-rs232
cargo xtask build xiaos3 repeater-bridge-espnow
cargo xtask build rak3112 repeater-bridge-espnow
```

Without `EM_OTA_PUBKEY` the ESP32-S3 ones (`xiaos3`, `rak3112`) are dev builds: read
[Dev builds accept updates from anyone](flashing.md#dev-builds-accept-updates-from-anyone) first.

`cargo xtask build all` builds them too. Build requirements, the image names and the output folders
are in [building.md](building.md). Flash as for the same board's other images
([flashing.md](flashing.md)), for example:

```sh
cargo xtask flash xiao repeater-bridge-rs232 --serial <SERIAL>
cargo xtask flash xiaos3 repeater-bridge-espnow --serial <MAC>
```

Back up the node first, as flashing.md says. The node keeps its identity and settings.

### Switching an existing repeater by OTA

A bridge image is the same node role as the plain repeater (`repeater`), so over-the-air updates
move a node between them, as between the plain and the uplink images
([ota.md](ota.md#switching-between-feature-sets)):

- **ESP32-S3**: upload the bridge image's `.ota` package (for example
  `xiao_esp32s3_repeater_bridge_espnow.ota`) to a plain repeater, and the plain repeater's `.ota`
  to take the bridge away. The node accepts only packages signed with its own key, so sign the
  packages you build with the same key as the node's image ([ota.md](ota.md#signing-releases)).
- **nRF52840**: use the bridge image's `-ota.zip` with BLE DFU, as for any repeater
  ([ota.md](ota.md#nrf52840-boards-ble-dfu)).

The node keeps its identity and settings.
