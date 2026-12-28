# Writing a companion app

How an app on a phone or a computer talks to an EmberMesh companion node. This page is a map: it
says which transports exist, how frames are carried, and where the protocol is implemented. It
does not restate the protocol. The protocol is MeshCore's companion protocol, and the code is the
specification.

You need to know the MeshCore companion protocol, or be ready to read its source.

## The compatibility promise

An EmberMesh companion speaks the same protocol as ZephCore and MeshCore's companion radio, so an
app written for either works unchanged. EmberMesh does not change opcodes, response codes, push
codes or frame layouts. The rule is in [AGENTS.md](../../AGENTS.md#compatibility), and golden
vectors from the C++ code check it (see [Architecture](architecture.md#how-conformance-is-guaranteed)).

What can differ is behavior around the protocol: which link gets a reply, what is refused over
WiFi, timing. Those are listed in [differences.md](../differences.md#companion-links).

## Transports

| Transport | Boards | Framing |
|---|---|---|
| BLE (Nordic UART Service) | Every companion | One GATT write or notification is one frame |
| USB serial | Every companion | `<` and `>` frames (below) |
| TCP, port 5000 | XIAO ESP32-S3 companion only | The same `<` and `>` frames. No authentication |

A companion can serve more than one transport at once. See
[Companion links](../differences.md#companion-links) for how replies and pushes are routed.

### Serial and TCP frames

Both use the same byte stream format. All lengths are little-endian.

| Direction | Bytes |
|---|---|
| App to node | `<`, length (u16), payload |
| Node to app | `>`, length (u16), payload |

The payload is one companion frame: the first byte is a command opcode (to the node) or a
response or push code (from the node). The largest payload is 176 bytes (`MAX_FRAME_SIZE`).
The node truncates a longer serial frame, and a TCP client that sends one is disconnected.

For example, the app command `CMD_DEVICE_QUERY` (opcode 22, `0x16`) with app version 3 is these
bytes:

```text
3c 02 00 16 03
```

The node answers with `RESP_CODE_DEVICE_INFO` (code 13), an 82-byte frame with the firmware version
code, the contact and channel limits, the BLE PIN, the build date, the manufacturer and the version
string. It arrives as `3e 52 00 0d ...`. Over TCP the PIN field is 0. The version string is
`EmberMesh v1.19.0.1`; on a pre-release it is `v1.19.0.1-rc.8`, which is all that the field holds.

The framing is implemented in `frame.rs` of `ember-meshcore` (`meshcore/src/frame.rs`), and for TCP
in `em-app/src/link/tcp.rs`. The USB link is `em-app/src/link/usb.rs`.

### BLE

The node advertises the Nordic UART Service, UUID `6e400001-b5a3-f393-e0a9-e50e24dcca9e`:

| Characteristic | UUID | Use |
|---|---|---|
| RX | `6e400002-b5a3-f393-e0a9-e50e24dcca9e` | The app writes a frame here (write or write without response) |
| TX | `6e400003-b5a3-f393-e0a9-e50e24dcca9e` | The node notifies frames here |

Both need an authenticated link, so the app must pair first. Pairing is LE Secure Connections
with a passkey: the default PIN is `123456`, and the node accepts only LESC. The PIN can be read
from the `CMD_DEVICE_QUERY` reply on USB and BLE, and changed with `CMD_SET_DEVICE_PIN`. The
attribute table is ZephCore's, handle for handle, so a phone's cached handles stay valid. See
[Bluetooth services](../differences.md#bluetooth-services) and
[BLE connection pacing](../differences.md#ble-connection-pacing). The GATT code is in
`em-app/src/ble/host.rs`.

### WiFi

The XIAO ESP32-S3 companion serves the app over TCP on port 5000, once you set a network. The port
has no authentication, and the node refuses signing, key import and a few more commands over it. It
also refuses the key export, unless the owner turned on `wifi.keyexport` (off by default).
Read [companion-wifi.md](../companion-wifi.md) before you build on it. The app must handle a
dropped connection: the node sends a keep-alive and drops a silent client after about 30 seconds.

## Where the protocol is implemented

| What | Where |
|---|---|
| Opcodes, response and push codes, fixed-layout frames | `meshcore/src/companion.rs` in `ember-meshcore` |
| Serial frame codec | `meshcore/src/frame.rs` in `ember-meshcore` |
| The command dispatcher (every opcode, its length checks and replies) | `embermesh/src/roles/companion/protocol.rs` |
| Contacts, messages, offline queue, ACKs | `embermesh/src/roles/companion/handler.rs` |
| The app's CLI (`CMD_RUN_CLI_COMMAND`) | `embermesh/src/roles/companion/cli_host.rs`, and [cli.md](../cli.md) |
| The node's own contact (v-contact) | `embermesh/src/roles/companion/vcontact.rs` |
| Fan-out over USB, BLE and TCP | `em-app/src/link/mod.rs` |

An opcode the firmware does not know gets `ERR_CODE_UNSUPPORTED_CMD`. An app should handle that
reply, because older and newer firmware support different opcodes. Check
[differences.md](../differences.md#not-available) for commands that EmberMesh does not have.

`meshcore/src/companion.rs` cites the C++ lines it comes from
(`examples/companion_radio/MyMesh.cpp` in MeshCore). For the full behavior of a command, read that
file in the upstream MeshCore repository, and the ZephCore equivalent, `app/CompanionMesh.cpp`.

## EmberMesh differences that apps meet

All are in [differences.md](../differences.md). The ones that change what an app sees:

- **Replies go to the app that asked.** A reply goes to the link its command came from. Other
  connected apps get a copy only when they have room. Pushes go to every connected app.
- **The contact list goes only to the app that asked**, and stops if that app leaves.
- **Replies with secrets stay private.** The key export, `get prv.key`, `get wifi.pwd`, the BLE PIN
  and signatures go to the asking app only, and never to TCP. The one exception is the key export a
  TCP app asks for with `wifi.keyexport` on.
- **Over TCP some commands answer `RESP_CODE_DISABLED`:** private key import, signing,
  `CMD_SET_DEVICE_PIN`, `CMD_FACTORY_RESET` and, by default, private key export. An app that needs the private key over TCP should
  ask the user to turn on
  [`wifi.keyexport`](../companion-wifi.md#apps-that-need-the-private-key), or to connect over USB
  or Bluetooth.
- **No transmit until a radio preset is set.** Sending a message or an advert before that fails.
  See [Transmit guard](../differences.md#transmit-guard). An app that sets the radio with
  `CMD_SET_RADIO_PARAMS` opens it after a reboot.
- **Commands from the node's contact.** A chat message to the v-contact runs the CLI. See
  [Companion v-contact](../differences.md#companion-v-contact).
- **BLE bonds do not carry over from ZephCore**, so an app that stores a node must pair again.

## Test against em-host

`em-host` runs a companion on your PC with a TCP link, so you can test an app with no radio and no
board. The link speaks the same `<` and `>` frames as the ESP32-S3's.

Write a topology file:

```text
# nodes.txt
node r1 repeater seed=1
node c1 companion seed=2 tcp=5000
link r1 c1 snr=8 rssi=-80 loss=0.1
```

Run it:

```sh
cargo run -p em-host -- nodes.txt
```

Connect your app to `127.0.0.1:5000`. With `--net` and no `tcp=` option, each companion gets a
port from 5000 up. The link binds to loopback unless you pass `--bind <address>`: anything else
exposes the unauthenticated protocol to that network, so use it only on a network you trust.
The node's identity is made by a simulation RNG that is not cryptographic, so never use it on a
real network.

You can also type commands on stdin (`c1: advert`, `:nodes`, `:time`, `:run <ms>`) or run a
script with `--script FILE`. `--virtual` runs as fast as possible instead of in real time. Add
`--state-dir DIR` to keep each node's files between runs. `em-host --help` prints the full list.

Differences from a real node: em-host's TCP link accepts a new client by replacing the old one
(see `em-host/tests/tcp.rs`), where the ESP32-S3 refuses a second connection while one is open
([companion-wifi.md](../companion-wifi.md#how-it-behaves)). Do not rely on either behavior.

The TCP frames are the ones exercised by `em-host/tests/tcp.rs`. Running a third-party app against
em-host has not been tested yet.

## Conformance for app authors

The `companion.json` suite in `ember-meshcore/vectors/` records 24 sessions of app frames and the
node's replies, produced by running ZephCore's C++ companion. Use it as test data for a decoder. It
is described in `vectors/README.md` of `ember-meshcore`.

## See also

- [Architecture](architecture.md)
- [Companion WiFi](../companion-wifi.md)
- [CLI reference](../cli.md)
