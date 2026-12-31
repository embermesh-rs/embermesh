# CLI reference

The text commands of every EmberMesh role. EmberMesh ports ZephCore's CLI, so command names,
arguments and reply texts match ZephCore's `CLI_commands.md`, except where this page marks a
difference.

Markers used on this page:

- **ZC** (no mark): same command and reply as ZephCore. Most rows.
- **EM**: EmberMesh only, or different from ZephCore. Each one is also in
  [differences.md](differences.md).
- **ZC-only**: a ZephCore command EmberMesh does not have. See [Not in EmberMesh](#not-in-embermesh).

## How to send commands

| Path | Roles | Notes |
|---|---|---|
| USB serial console | repeater, room server, sensor, observer (its own commands: see [Observer](#observer)) | Open the port and press Enter. Printable text before a companion session starts goes to the CLI. nRF54L15: UART console on the board's USB-serial bridge, 115200 8N1. ESP32-S3: the chip's USB-Serial-JTAG port; output is dropped while no program reads it. |
| USB serial console of a companion | companion (nRF54L15: `-dev` images only) | The port carries the app's messages too. Type a command and press Enter: there is no prompt, and an empty line shows nothing. A pause of more than 2 seconds in a line drops what you typed. After an app used the port: nRF52840, close the app and open the port again; ESP32-S3 and nRF54L15, close the app and wait 2 seconds before you type **(EM)** (a first command pasted with its line end is ignored: press Enter yourself). Only one program can use the port at a time. |
| Companion app, "CLI" | companion | Also over USB or the nRF54L15 UART in `-dev` images. |
| Remote, over the mesh | repeater, room server, sensor: admins only. Companion: contacts with the remote-CLI permission, and only the commands upstream MeshCore's companion has. | See [Local and remote](#local-and-remote). |
| KISS | KISS | No text CLI. The port carries raw KISS frames. |

Commands are case-sensitive. Nothing is lower-cased before matching.

A command longer than 4 characters whose third character is `|` (for example `a7|reboot`) has its
first three characters taken off before it runs, and echoed at the start of the reply. The app
uses this to match replies to requests.

Most commands match on a prefix, as in ZephCore. `ver` also answers to `version`.

Replies are cut to 160 bytes for remote commands and 255 for local ones **(EM: ZephCore can overflow here)**.

An unknown command replies `Unknown command`. An unknown `get` replies `??: <key>`. An unknown
`set` replies `unknown config: <text>`.

### The word `default`

Every `set` that takes a number or an on/off value also accepts `default`. It restores what a
factory-fresh node boots with. `set radio default` restores all four radio values together.

## Local and remote

A command sent locally has timestamp 0. A command sent over the mesh has the sender's timestamp.
EmberMesh treats a mesh command with timestamp 0 as **remote** **(EM)**. ZephCore treats it as
local, which exposes the local-only commands to any admin.

These commands work locally only. Sent remotely they fall through to the error replies above:

`get acl`, `get prv.key`, `set freq`, `log` (dump), `stats-core`, `stats-radio`, `stats-packets`,
`erase`.

`get public.key` and `set prv.key` are not local-only. `set prv.key` and `get prv.key` follow the
node's key export and import switches (on by default, as in ZephCore and MeshCore). Remote CLI
commands are checked for replay: a repeated or older timestamp from the same contact is refused
**(EM)**.

On a repeater, room server or sensor, only a client whose access-list entry is admin may send CLI
commands. Guests get login and telemetry only.

On a companion, a contact with the remote-CLI permission reaches only these commands (the set
upstream's companion has): `get`/`set radio`, `freq`, `af`, `dutycycle`, `int.thresh`, `cad`,
`radio.rxgain`, `tx`, `rxdelay`, `txdelay`, `direct.txdelay`, `agc.reset.interval`,
`path.hash.mode`, `multi.acks`, `name`, `tz.offset`, `ble.name`, `adc.multiplier`, `buzzer` (boards
with one; `target` and `full` excepted), the [`gps`](#gps) commands except `gps setloc` and
`gps advert` (of the GPS guard, only `gps guard`, `gps fence` and `gps ref`, which read); `reboot`, `poweroff`, `shutdown`, `board`, `ver`, and **(EM)** the
[find me](#find-me) commands. Anything else replies `Unknown command`. (Upstream's list also names `set pin` and the
`wifi.*` commands. EmberMesh passes them through. `set pin` replies `unknown config: ...`: change
the BLE PIN from the app. The `wifi.*` commands exist on companions with WiFi only.)

## System

| Command | Reply or effect |
|---|---|
| `ver` | `EmberMesh v<MeshCore base>.<revision> (Build: <date>)`, with `-rc.<n>` after the revision on a pre-release **(EM: ZephCore prints `1.18.3-zephcore` style)** |
| `board` | Board name |
| `power` | `batt:<mV> mV usb:<yes\|no\|n/a> solar_chg:<..> ext:<yes\|no> charger:<yes\|no>` |
| `reboot` | `OK - rebooting` |
| `poweroff`, `shutdown` | `OK - powering off`. Wake with the board's wake button; see [flashing.md](flashing.md#heltec-t1-and-t-echo-notes). ESP32-S3: deep sleep. The XIAO wakes on its user button, the T-Beam Supreme on BOOT; the RAK3112 and the Station G2 need EN/RESET or a power cycle. **(EM)** Refused from an app connected over WiFi: `Err - not available over WiFi, use USB or Bluetooth` ([companion-wifi.md](companion-wifi.md#what-a-tcp-client-cannot-do)) |
| `clkreboot` | Set the clock to 15 May 2024 and reboot: `OK - clock reset, rebooting`. That time is not kept, and neither is the old one: after the reboot the clock is unset until it is set again (admin or app time sync, GPS, mesh time sync or network time, whichever the node has) |
| `start dfu` | nRF52840: `OK - rebooting to UF2 DFU`. nRF54L15: `Err: no DFU bootloader on this chip - flash over SWD`, no reboot. ESP32-S3: `OK - rebooting to ESP32 download mode`; the chip then stays in its ROM loader until EN/RESET, a power cycle, or an xtask flash or reset (see [flashing.md](flashing.md#download-mode-and-power-off)). **(EM)** Refused from an app connected over WiFi, as `poweroff` |
| `start ota` | **(EM)** Starts an over-the-air update; steps in [ota.md](ota.md). nRF52840: `OK - rebooting to BLE OTA DFU`, then the bootloader waits for a DFU package over BLE. With the GDFU bootloader (version starting `gdfu-`; tested on one board) the reply is `OK: 0x<8 hex digits>`, the node's target ID, and the bootloader waits for a radio update (see [ota.md](ota.md#nrf52840-with-the-gdfu-bootloader)). ESP32-S3 companion and plain repeater and room server: `Started: http://192.168.100.1/update`, then the node reboots into OTA mode (hotspot `EmberMesh-OTA`). With `ota.ap password` the reply ends ` (WPA2 key <16 characters>)`; on a dev build with an open hotspot it ends ` (WARNING: dev build, unsigned updates accepted)`. In OTA mode: `OTA already active`. ESP32-S3 observer: `Started: http://<its network address>/update`, no reboot (its console shows `-> ` before the reply). ESP32-S3 `repeater_uplink` and `room_server_uplink` (no hotspot): the same on their WiFi station, no reboot; with the uplink off this boot `Error starting OTA: WiFi is off - set uplink.wifi.ssid, uplink.wifi.psk, uplink.enable on, then reboot`, without a network address yet `Error starting OTA: WiFi not connected - check uplink.wifi.ssid, uplink.wifi.psk and get uplink.status` (see [ota.md](ota.md#uplink-images)). `Error starting OTA: <n>` if the hotspot or page is not running or the observer has no address yet. ESP32-S3 sensor and KISS, and the nRF54L15: `Err: no OTA in this build - flash over USB` |
| `start gdfu.proxy` | nRF52840, every role. **(EM)** Only on the local console, or from the companion app over USB or Bluetooth. With the GDFU Companion bootloader: `OK - rebooting to GDFU proxy`, then the bootloader passes updates from the GDFU app on to other nodes over the radio. It returns to EmberMesh by itself. With the GDFU bootloader of a target node: `Err: GDFU target bootloader - use start ota`. With any other bootloader, and on other chips: `Err: no GDFU Companion Bootloader`. Over the mesh, also from an admin: `Unknown command`. From an app connected over WiFi: refused, as `poweroff` |
| `stop ota` | ESP32-S3 in OTA mode: `OTA stopped`, then a reboot to normal operation. ESP32-S3 observer and uplink images, with the upload page open: `OTA stopped`, no reboot. Otherwise on those roles: `OTA not active`. Everywhere else: `Not supported` |
| `powersaving`, `powersaving on`, `powersaving off` | `on` / `off`. On nRF boards, and on the ESP32-S3 images with no light sleep (on the XIAO ESP32-S3 and the RAK3112 the companion, KISS, observer, uplink and bridge images, and every Heltec WiFi LoRa 32 image), the setting is stored and replies `on - Immediate effect`; nothing changes. On the XIAO ESP32-S3 and RAK3112 repeater, room server and sensor images (light sleep) it takes effect at once, and `powersaving on` replies `on - After <n> s (console window)` while the awake window after boot or a user action is still open, else `on - Immediate effect` (ZephCore's replies). It is on by default on a new XIAO ESP32-S3 or RAK3112 repeater or room server and off on a sensor, as in ZephCore (see [Light sleep](differences.md#esp32-s3-light-sleep)) |
| `get pm` | XIAO ESP32-S3 and RAK3112 repeater, room server and sensor (the RAK3112 is an untested board): `> on asleep 87.3% awake 12s of 98s`, with ` win <n>s` appended while the awake window is open (`off` in place of `on` with `powersaving off`). The first two fields are ZephCore's; it then prints sleep and wake-cause counts, which esp-rtos does not expose, so this reply has the time awake and the time covered instead **(EM)**. Every other image: `Error: no light sleep on this build` |
| `erase` | **Local only.** Factory reset: formats `/lfs` and erases the BLE bonds, then reboots. Replies `File system erase: OK - rebooting` **(EM: always replies OK, even if the erase fails)** |
| `clear stats` | `(OK - stats reset)`. Also zeroes `max` and `ceil` and the radio's counters in `lbt.stats`, the `flood.retry.stats` and `flood.drop.stats` counters **(EM)** and the `filter` counters |

## Clock

| Command | Reply or effect |
|---|---|
| `clock` | Current UTC time |
| `clock sync` | Set the clock from the sender's timestamp. A later time is set at once: `OK - clock set: <time>`. An earlier one is slewed: the clock runs at 11/12 speed until it matches, so it never goes back (`OK - clock slewing back <n> s`; a minute ahead takes 12 minutes, an hour 12 hours). A time before the firmware's build day is refused: `ERR: clock cannot go before the build day` |
| `time <unix>` | Set the clock, as `clock sync`: `OK - clock set: <time>`, `OK - clock slewing back <n> s`, or `(ERR: clock cannot go before the build day)`. On a repeater, room server or sensor, a wrong time sent by a remote admin locks nobody out: send the right one before the node reboots **(EM)** |

A new set while the clock is slewing starts from the time shown: an earlier time restarts the slew,
a later one steps the clock and ends it. The companion app's time sync, GPS, network time and the
mesh time sync are slewed the same way. `clkreboot` is the one command that moves the clock back at
once. A reboot in the middle of a slew resumes it: the node restarts from the time it showed and
keeps slewing to the target. `clock sync` refuses a sender time of 4294967295 (it would wrap to 0),
and the mesh time sync cannot set an earlier time while a slew is running.

## Advertising, neighbours and access

| Command | Reply or effect |
|---|---|
| `advert` | Flood advert. `OK - Advert sent` **(EM: `Err - radio not configured` or `Err - radio change pending, reboot to apply` while transmit is off)** |
| `advert.zerohop` | Zero-hop advert. `OK - zerohop advert sent`, with the same EM refusals |
| `neighbors` | One `<4-byte key hex>:<age s>:<SNR>` line per neighbour, newest first, or `-none-`. Sensor and room server reply `not supported` |
| `neighbor.remove <pubkey hex>` | `OK`, or `ERR: bad pubkey`. A key prefix matches |
| `discover.neighbors` | Repeater only. `OK - Discover sent`; anything after the command gives `Err - discover.neighbors has no options`. EM refusals as for `advert` |
| `password <new>` | Set the admin password (up to 15 characters). `password now: <new>`. An empty password replies `Error: empty admin password` **(EM: so does one of only spaces)**. One equal to the guest password, or to a set read-only password, replies `Error, must differ from guest and ro passwords` |
| `setperm <perms hex> <pubkey hex>` | Repeater, room server, sensor. App format. `OK`, `Err - bad params`, `Err - bad pubkey`, `Err - invalid params`. Saved at once **(EM)**; on the room server about 5 s later, or before a reboot or power-off |
| `setperm <pubkey hex> <perms dec>` | Same, Arduino format. `setperm <pubkey hex> 0` removes the client. It also lets a client back in that is refused because its clock was once far ahead: remove it, then let it log in again with the right time. Do it on the local console, or from another admin if the node's clock was set by a trusted source **(EM)**. Check the node's clock first, and set it with `time <unix>` if it is behind: what someone recorded of that client that is dated after the node's time can work again after the removal. On the local console of a node whose clock no trusted source has set, any older recording of it can too. See [differences.md](differences.md#security-and-access) |
| `get acl` | **Local only.** Repeater, room server, sensor. `ACL:` then one `<perms hex> <pubkey hex>` line per entry. Guest entries (permissions 0) are skipped |
| `room.post <message>` | Room server. Post as the server: `OK`, or `Err - empty message` |
| `io`, `io <hex>`, `io r\|s\|t <hex>` | Sensor. Reads the board's GPIO word in hex, or writes it, or resets, sets or toggles the given bits, and replies the word read back. Whole word only: `iox` is not `io`. Unreadable hex: `Err - bad params`. **(EM: no board here has GPIO; it reads 0 and ignores writes)** |

## Radio

Radio changes made with `set radio` and `set freq` are saved at once but run after a reboot. Until
then, `get radio` shows the saved preset and `get radio.active` shows the one the radio runs.

**On a companion**, `set tx` is also saved at once but used only after a reboot, and `tempradio`
replies `OK` but changes nothing. Changing the power in the phone app works at once.

| Command | Reply or effect |
|---|---|
| `get radio` | `> <freq>,<bw>,<sf>,<cr>` (the saved preset, in the form `set radio` takes) |
| `get radio.active` | **(EM)** `> <freq>,<bw>,<sf>,<cr> tx=<dBm> tx_enabled=<0\|1> (<open\|not configured\|pending reboot\|settings not applied>) tx_blocked=<n> pkt_status_retries=<n> rssi_zero=<n> dc:<on\|off\|fallback\|forced-off>`, then ` restarts=<n> (<reason>)` once the node had to restart its radio chip. `settings not applied`: the radio did not take the settings asked for; the preset shown is the one it receives on, or `unknown` while it is off the air and being retried. `tx_blocked` counts frames refused by the transmit guard. `dc:` is the RX duty-cycle state. `restarts` counts the resets of a radio chip that did not work, since boot, with the reason for the last: `no answer`, `chip reset` (it lost its settings or left receive), `no irq` (events without a cause to read), `cad` (channel probes did not finish), `rx start` (receive did not start), `settings` (it kept failing to take them), or `tx` (three transmits in a row failed, although the chip looked sound) |
| `set radio <freq>,<bw>,<sf>,<cr>` | Comma-separated, no spaces. freq in the radio's range (150-960 MHz; an LR2021 also 1900-2500), bw a LoRa bandwidth (7.8, 10.4, 15.6, 20.8, 31.25, 41.7, 62.5, 125, 250, 500 kHz; an LR2021 has 31.25 and up, plus 203, 406, 812 and 1000; an LR1110, on the T1000-E and ThinkNode M3, has 10.4 and up), sf 5-12, cr 5-8, or `default`. `OK - reboot to apply`, or `OK - reboot to apply (CAD reset)` when freq, bw or sf changed. On error: `Error: freq 150-2500, bw 7-500 (a LoRa bandwidth), sf 5-12, cr 5-8, or default` (`10-500` on an LR1110). For a frequency within 150-2500 that the radio lacks, the reply names the radio's range instead (`150-960`, or `150-960 or 1900-2500`). **(EM: the first set of a preset on a fresh node also opens transmit, after the reboot)** |
| `tempradio <freq>,<bw>,<sf>,<cr>,<mins>` | Run a preset for `<mins>` minutes, then go back. Does not change saved prefs. Takes the same frequencies as `set radio`. `<mins>` is 1 to 35000. `OK - temp params for <mins> mins`, or `Error: freq 150-2500, bw 7-500 (a LoRa bandwidth), sf 5-12, cr 5-8, timeout 1-35000` (`7-1000` on an LR2021, `10-500` on an LR1110; the radio's own range is named as for `set radio`) |
| `get freq`, `set freq <mhz>` | Frequency alone. `set freq` is local only, takes the same frequencies as `set radio`, reboot to apply. On error: `Error: range 150-2500 MHz, or default`, or with the radio's range for a frequency it lacks |
| `get tx`, `set tx <dbm>` | TX power. Range -9 to the board's ceiling **(EM: the ceiling is per board: 22 dBm, except 19 on the B&Q Station G2; `set tx 30` on a 22 dBm board replies `Error: range -9 to 22 dBm, or default`)**. Replies `OK - tx power=<n> dBm` |
| `get dutycycle`, `set dutycycle <pct>` | `> 10.0%`. 10-100. `OK - <pct>%`. An average: a very busy node can send about twice this in an hour (see [Send queue](differences.md#send-queue)) |
| `get af`, `set af <0-9>` | Raw airtime factor. Default 9 (10% duty cycle) |
| `get int.thresh`, `set int.thresh <n>` | Interference threshold: dB above the noise floor, 0 (default) is off. While the channel reads louder than that, packets wait. **(EM: the noise floor follows noise that stays, so the node sends again, after some minutes at the default `probe.interval`)** With a threshold of 3 dB or less, or noise far above the floor, the node can stay silent for as long as the noise lasts. A value outside 0 to 255, or not a number: `Error: range 0-255, or default`. `Error: not supported on companion` there |
| `get multi.acks`, `set multi.acks <0\|1>` | Extra ACK sends |
| `get path.hash.mode`, `set path.hash.mode <0\|1\|2>` | Path hash size mode. Default 1 |
| `get radio.rxgain`, `set radio.rxgain <on\|off\|0\|1>` | RX gain boost, applied live. `Error: unsupported` where the radio has none |
| `get radio.fem.rxgain`, `set radio.fem.rxgain <..>` | External front-end LNA in the RX path: `on` (default) receives through the LNA, `off` bypasses it (about 17 dB less sensitive, less current). Applied at once and saved; transmit is unaffected. Only the Heltec T096, V4.3 and V4-R8 can switch it; every other board (the V4.2 too) answers `Error: unsupported` and the setting is saved anyway |
| `get rxduty`, `set rxduty <0\|1\|on\|off>` | RX duty cycle. `OK - rxduty=<n> (reboot to apply)`. **(EM: only the companion and sensor honour it; a repeater, room server or KISS modem always listens continuously, and `get radio.active` shows `dc:forced-off`)** |
| `get txdelay` | `> slots (est=<n> win=<n>)`: every forward and every retry after a busy channel waits a random number of listen-before-talk slots, 1 to `win`. `est` is the contention estimate (copies heard per forward) and `win` grows with it, from 16 to 64. A companion always shows `est=-1.0 win=0` |
| `get rxdelay`, `get direct.txdelay` | `> adaptive (...)`. Deprecated |
| `set txdelay`, `set rxdelay`, `set direct.txdelay` | Accepted and ignored: `OK (ignored: ... is now adaptive)` |
| `get agc.reset.interval`, `set agc.reset.interval` | `Removed - Automatic AGC reset is on` |
| `get freqerr` | `not available` (LR2021 only in ZephCore) |
| `get dc.restarts` | Count of RX duty-cycle re-arms. Read it as a rate |
| `get cad` | Always `> on` |
| `get cad.stats` | Adaptive CAD status, or `not available` |
| `get lbt.stats` | Listen-before-talk outcomes: `> streak:<ms>ms max:<ms>ms ref:<n> ceil:<n>`, then the radio's counters ` clr:<n> busy:<n>(<n>%) rx:<n> err:<n> gate:<n> slot:<ms>ms cad:<n>s` (` lbt:none gate:<n> slot:<ms>ms` for a radio without a channel check). `streak` is how long the channel check has refused every transmit, `max` the longest such time, `ref` the refusals in the current streak, and `ceil` the packets sent without the check because of `cad.ceiling`. `clr` and `busy` are the check's verdicts, `rx` the busy ones that a reception confirmed, `err` failed checks or starts, `gate` sends refused before the check, `slot` the slot width and `cad` the symbols per check |
| `get cad.ceiling`, `set cad.ceiling <5-59\|default>` | Seconds a packet may be held back by a busy channel, from its first refusal, before it is sent without the channel check. Default 15. Applied at once. Error: `Error: ceiling is 5-59 seconds, or default` |
| `get cad.auto`, `set cad.auto <on\|off>` | Adaptive CAD staircase. Default on |
| `get cad.offset`, `set cad.offset <-8..12>` | Operating detection-peak offset. Default 0 |
| `get cad.busycap`, `set cad.busycap <0\|10-90>` | Faint-tolerance cap in percent. Default 15; 0 is off |
| `get probe.interval`, `set probe.interval <0\|10-255>` | Seconds between radio probes. Default 15; 0 stops CAD probing |
| `set cad.reset` | Clear CAD statistics and return the offset to 0: `OK - CAD probe stats cleared, detPeak offset reset to <n>` |
| `get extra.sf`, `set extra.sf ...` | Side detectors for LR2021 radios only. On SX126x boards `set` replies `Error: unsupported or invalid extra SF config` |

## Forwarding and adverts

| Command | Reply or effect |
|---|---|
| `get repeat`, `set repeat <on\|off>` | Forwarding. A room server and a sensor never forward: `set repeat on` on either replies `ERR - repeat now deprecated`. On a companion it is off-grid mode: local only, moves the radio to the nearest of 433.000, 869.495 or 918.000 MHz |
| `get flood.max`, `set flood.max <0-64>` | Max flood hops. Default 64 |
| `get flood.max.unscoped`, `set flood.max.unscoped <0-64>` | For floods with no region. Default 64 |
| `get flood.max.advert`, `set flood.max.advert <0-64>` | For advert floods. Default 8 |
| `get flood.advert.interval`, `set flood.advert.interval <0\|3-168>` | Hours between flood adverts. Default 47. 0 is off |
| `get advert.interval`, `set advert.interval <0\|60-240>` | Minutes between zero-hop adverts. Default 0 (off). Stored in steps of 2 minutes |
| `get loop.detect`, `set loop.detect <off\|minimal\|moderate\|strict>` | Not on a companion. Default off; a repeater starts on `moderate` |
| `get flood.retry`, `set flood.retry <0-3\|off\|default>` | **(EM)** Resends of a packet that was not heard repeated. `> off` or `> <n>`. Default 1 on a companion, 0 (off) on every other role. Error: `Error: range 0-3, off, or default`. See [Flood resend and spam rules](#flood-resend-and-spam-rules) |
| `get flood.retry.wait`, `set flood.retry.wait <500-30000\|auto\|default>` | **(EM)** Milliseconds to wait for a repeat before a resend. `> auto` or `> <ms>`. Default `auto`; `default` sets `auto`. Error: `Error: range 500-30000, auto, or default` |
| `get flood.retry.stats` | **(EM)** `> tracked=<n> echoed=<n> resent=<n> rescued=<n> skipped=<n>`. Companion, repeater, room server, sensor |
| `get flood.advert.gap`, `set flood.advert.gap <0-1440\|off\|default>` | **(EM)** Repeater only. Minutes between forwarded flood adverts from one node. `> off` or `> <min>`. Default 0 (off). On another role both `get` and `set` reply `Error: not supported on <role>` (`companion`, `room_server`, `sensor`). Error: `Error: range 0-1440, off, or default` |
| `get flood.rate`, `set flood.rate <0-255\|off\|default>` | **(EM)** Repeater only. Floods forwarded per minute from one source. `> off` or `> <n>`. Default 0 (off). On another role both `get` and `set` reply `Error: not supported on <role>`. Error: `Error: range 0-255, off, or default` |
| `get flood.drop.stats` | **(EM)** Repeater only: `> hops=<n> loop=<n> advert=<n> rate=<n>`. Other roles reply `??: flood.drop.stats` |
| `get twin.guard`, `set twin.guard <on\|off\|default>` | Repeater only (ZephCore 1.19.1): do not forward a damaged copy of a flood already forwarded. `> on, <n> refused` or `> off, <n> refused`: the switch and the copies refused since boot or `clear stats`. Default on. Error: `Error: must be on, off or default`. Other roles reply as to an unknown key (`??: twin.guard`). See [Twin guard](#twin-guard-repeater) |
| `gps advert`, `gps advert <none\|share\|prefs>` | Whether adverts carry a location |

A successful `set` of any of the new commands replies `OK` and is saved.

### Request filter

Repeater only. Automated tools that poll or log in to a node that never answers keep flooding the
mesh with requests. The repeater tracks flood requests (`REQ`) and logins (`ANON_REQ`) per pair of
requester and target. When a pair has had **8 requests with no reply over at least 2 hours**, it is
*dead*: the repeater forwards **one of its requests per hour** and refuses the rest. A pair that has
been answered before is dead only after **7 days** without a reply (and at least 8 requests). Any
reply from the target to the requester (a response, a path return or a message, flooded or direct)
makes the pair live again at once. A refused request waits at most an hour for the next forwarded
one, so a target that comes back is found.

**Sweepers.** A requester that asks many targets, each only now and then, never builds a dead pair.
The repeater also follows each requester across all its targets. One with **16 requests to about 8
or more different targets over at least 2 hours** and no reply to it in that time is a sweeper: the
repeater forwards one of its requests per hour, whatever the target. Requests to a target that has
answered it (and whose pair is not dead) still pass. A reply to it from one of the targets it asked
ends this at once. A reply from another node, such as traffic to another node with the same 1-byte
hash as the requester, usually does not. Both are approximate, because the repeater tells targets
apart by only 5 bits of their hash, so by 32 values: two targets with the same value count as one,
and a reply from a node with the same value as a target it asked ends this too. 16 requesters are
followed, in RAM only: a restart forgets them, and one not heard for 24 hours is forgotten.

The filter knows a requester only by the bytes in the packet (1 byte of a request's sender, 4 of a
login's), and anyone can forge those. So a sender nearby can make somebody else look like a sweeper
and hold that requester back to one request per hour. `filter sweepers off` ends it.

Direct messages, channel messages, ACKs, path returns, adverts, direct-routed packets and requests
addressed to this repeater are never refused. Requests are matched on what the packet shows: a
request's 1-byte source and destination hashes, a login's first 4 bytes of the sender key and the
destination hash. Same commands and replies as ZephCore 1.19.2; stock MeshCore has none.

| Command | Reply or effect |
|---|---|
| `filter`, `filter status` | `> on, pairs 43/128, dead 7, refused req:1000 anon:234, probes 56, timed out 3, sweepers on 1, refused 87`: the switch, pairs tracked, dead pairs, requests and logins refused by the dead-pair rule, requests of dead pairs forwarded (probes), pairs forgotten after 7 days unheard, then the sweeper switch, the sweepers now and their requests refused. Counters since boot, `clear stats` or `filter clear` |
| `filter on`, `filter off` | `OK - filter on`, `OK - filter off`. Default **on**. Off only stops the refusals (both rules): pairs and requesters are still tracked, and switched on again the filter acts on what it has learned. Saved in `prefs.json` |
| `filter sweepers on`, `filter sweepers off` | `OK - sweepers on`, `OK - sweepers off`. Default **on**. The sweeper rule alone: off, sweepers are still tracked and listed, and only the dead-pair rule refuses. Saved in `prefs.json` |
| `filter dead` | Sweepers first, then dead pairs, most refused first: `> bf>* u212 3m b1>80 r47 5m 3e2fc4ff>af r812 2h`. A sweeper is the requester and `>*`, its requests since the last reply to it and the time since it was last heard (`m`, `h`, `d`). A pair is requester `>` target (a login shows 4 bytes of the sender key), its refused requests and the time since it was last heard. `> (none)` with neither |
| `filter top` | Pairs by request rate, answered ones included: `> 22>67 40/h dead ec>bc 12/h 5f>80 2/h u5`. `dead`, or `u<n>`: n requests without a reply so far. The rate is an estimate that decays by half every hour; `128+/h` means at least that. `> (none)` with no pair |
| `filter clear` | `OK`. Forgets every pair and requester and zeroes the counters; the switches stay as they are |

Any other argument replies `Err - filter [on|off|status|dead|top|clear|sweepers on|off]`. A list that
does not fit the reply (160 characters less a request tag, for a local command too) ends in `+`. 128
pairs are tracked; when the table is full, a one-off pair makes room before a busy or dead one. A
pair not heard for 7 days is forgotten. The table is kept in `/lfs/repeater/filter`, so a repeater
that restarts keeps what it learned; time switched off does not count. On any other role `filter` is
an unknown command. See [differences.md](differences.md#repeater-request-filter-zephcore-1192).

### Request rate limit

Repeater only, **(EM)**: not in ZephCore or MeshCore. A client that polls or logs in every few
seconds is limited at each repeater it passes through, whether or not the target answers. Each kind
of flood request (a `REQ` by source, target and length; a login by first hop, target and length)
may send **20 at once and then one every 30 seconds**; the rest are not forwarded. It is on by
default. Requests addressed to this repeater, and everything that is not a flood request, are never
limited. It is a guard for clients that misbehave, not against an attacker: the bytes it goes by
are not authenticated. See [differences.md](differences.md#repeater-request-rate-limit-embermesh).

| Command | Reply or effect |
|---|---|
| `filter rate`, `filter rate status` | `> on, keys 5/32, refused req:12 anon:340`: the switch, kinds tracked, requests and logins refused since boot or `clear stats`. `off` instead of `on` when switched off |
| `filter rate on`, `filter rate off` | `OK - rate limit on`, `OK - rate limit off`. Default **on**. Off forgets every kind and forwards everything. Saved in `prefs.json` only when it changes |

Any other argument replies `Err - filter rate [on|off|status]`. The table is not saved: a restart
empties it.

### Flood resend and spam rules

A **flood** is a packet that every repeater forwards. A node that sends a flood cannot know
whether anyone heard it. These settings help with that, and with nodes that send too much.

#### Auto-resend: `flood.retry`

When a node sends a packet, it listens for another node repeating it (an echo). If it hears no
echo within the wait, it sends the packet again. `flood.retry` is the most resends of one packet.
With `off` (0) nothing is tracked or resent.

- **Default.** A companion resends once (1). A repeater, room server and sensor do not (0).
  Channel messages have no ACK, so a resend is the only second chance they get.
- **The wait.** `flood.retry.wait` is how long to listen. `auto` is 1 s plus 8 airtimes of the
  packet, at most 30 s. Set a number of milliseconds (500-30000) if `auto` is too short for a
  dense mesh where repeaters hold packets back for a long time.
- **What counts as an echo.** The same payload, heard with one more hop (a flood) or one fewer
  (a direct packet). A copy that took another path also counts, so no resend follows. If the node
  was transmitting and missed the echo, it resends needlessly.
- **A resend is a byte-identical copy.** Nodes that already have the packet drop it as a
  duplicate, so a resend costs airtime but cannot deliver a message twice. If an echo arrives
  while the resend is still queued, the resend is withdrawn.
- **Never resent:** adverts, trace packets, multipart packets, packets marked do-not-retransmit,
  and direct packets with an empty path (zero-hop direct).
- **Limits.** Up to 4 packets are tracked at once; a packet sent while all 4 are busy is not
  tracked. A resend is dropped, not queued, if 2 or more packets are already waiting to send.
  Resends go through the normal duty-cycle limit and listen-before-talk.
- **Edge repeaters.** Keep `flood.retry` off on a repeater at the edge of the mesh. Nothing
  repeats its packets, so it would resend every time.

`get flood.retry.stats` counts, since boot or the last `clear stats`:

| Field | Meaning |
|---|---|
| `tracked` | Packets put in the tracker |
| `echoed` | Echo heard before any resend |
| `resent` | Resends queued |
| `rescued` | Echo heard after a resend |
| `skipped` | Resends not sent: transmit queue busy, no free packet buffer, the send failed, or the resend left the queue without being sent |

Example, after one message that nobody repeated and one that was:

```
get flood.retry.stats
> tracked=2 echoed=1 resent=1 rescued=0 skipped=0
```

#### Twin guard (repeater)

A repeater does not forward a damaged copy of a flood it already forwarded. The LoRa payload
CRC protects the last two payload bytes weakly, so a copy damaged there passes as good, has a new
packet hash, and would be flooded again, only to fail its MAC check at every recipient. The copy
is refused when a flood of the same type and length was forwarded in the last 60 s, differs from it
in 1 to 24 bits within the last 20 bytes (the rest identical), and the forwarded one was heard at
least twice on paths without this repeater. Encrypted payload types only (requests, responses,
text and channel messages, channel data, anonymous requests, path returns). It runs after the hop
limits and `loop.detect` and before the other spam rules, `filter rate` and the dead-pair filter.
The switch applies at once; `get twin.guard` shows the count.

```
get twin.guard
> on, 3 refused
```

#### Spam rules (repeater): `flood.advert.gap` and `flood.rate`

(Requests that arrive too fast, as from a poller, are also limited by [`filter rate`](#request-rate-limit).)

Both rules are off by default, apply only to floods the repeater would otherwise forward, and
only stop it forwarding. The repeater still reads the packet itself. They run after the hop
limits (`flood.max*`) and `loop.detect`.

- **`flood.advert.gap <minutes>`.** The repeater forwards at most one flood advert from the same
  node (the first 4 bytes of its key) per gap. The first advert from a node is always forwarded.
  When the repeater's clock was set by a trusted source (the console, an admin `time`, a
  companion `clock sync`, GPS), it also refuses an advert dated more than 5 minutes ahead of its
  clock, and that advert does not start a gap. The timestamp is not otherwise compared, so a
  node whose clock stepped back is not shut out. An exact replay is still caught by the
  repeater's table of packets already seen.
- **`flood.rate <packets per minute>`.** The repeater forwards at most that many floods per
  minute from one source. The minute is a fixed 60 s window that starts at the first packet.
  The source is read from the packet: the sender and destination hashes of a direct message,
  request, response or path packet; the channel hash of a channel message or channel data; a
  prefix of the sender's key for an anonymous request. Adverts, ACKs and other types are not
  counted.
- The repeater remembers 32 sources. When the table is full it reuses an expired slot, else the
  oldest.

`get flood.drop.stats` counts floods not forwarded since boot or the last `clear stats`:

| Field | Meaning |
|---|---|
| `hops` | Over a `flood.max*` hop limit |
| `loop` | Stopped by `loop.detect` |
| `advert` | Stopped by `flood.advert.gap` (too soon, or dated too far ahead) |
| `rate` | Stopped by `flood.rate` |

```
get flood.drop.stats
> hops=0 loop=2 advert=5 rate=11
```

**These rules limit a node that misbehaves, not an attacker.** A source hash and a channel hash
are plain header bytes that anyone can copy. An attacker can send packets that carry a victim's
hashes and use up the victim's `flood.rate` budget, or the whole budget of a channel. Fresh
node keys are cheap, so an attacker can also fill the 32-slot table with new sources. A forged
advert with a victim's key prefix can use up that node's `flood.advert.gap` once, holding its
real advert back for at most one gap. Turn a rule on only if you accept this.

**A low `flood.rate` is a denial-of-service lever.** Anyone in range can send floods that carry
the same hash as traffic you care about, and the repeater then stops forwarding that traffic
for the rest of the minute. This includes the public channel (channel hash `0x11`): a few faked
packets a minute can silence it through this repeater. Logins and other anonymous requests are
keyed on a prefix of the sender's key, which a faker can copy too, so they can be blocked the
same way. The lower the limit, the cheaper the attack.

No starting values are recommended: none has been tested on a live mesh. Turn on one rule at a
time, then watch `get flood.drop.stats` to see what it stops. If `rate` counts packets you want,
raise the limit or set `off`.

## Regions

Repeater, room server and sensor roles with a region table.

| Command | Reply or effect |
|---|---|
| `region` | The region tree, as indented text |
| `region load` | Then send indented region lines, one per line; a blank line commits. An unindented line that starts like a name cancels the load and runs as a command |
| `region save` | `OK` **(EM: always `OK`; a failed write is only logged)** |
| `region def <token> ...` | Build a tree in one line. Does not save |
| `region put <name> [<parent>]` | `OK - (flood allowed)`, `Err - unknown parent`, `Err - unable to put` |
| `region remove <name>` | `OK`, `Err - not empty`, `Err - not found` |
| `region get <name>` | The region, its parent and flood flag |
| `region home [<name>]` | Read or set the home region |
| `region default [<name>\|<null>]` | Read, set or clear the default flood scope |
| `region allowf <name>`, `region denyf <name>` | Allow or deny floods in a region |
| `region list <allowed\|denied>` | Names, or `-none-` |

## Identity and node settings

| Command | Reply or effect |
|---|---|
| `get name`, `set name <name>` | Name, with none of `[ ] \ : , ? *`. Error: `Error: name cannot contain [ ] \ : , ? *` |
| `get role` | `> companion`, `> repeater`, `> room_server` or `> sensor` |
| `get public.key` | `> <hex>`. Allowed remotely |
| `get prv.key` | **Local only.** The private key, 128 hex characters. Treat the output as a secret |
| `set prv.key <128 hex>` | Replace the identity. `OK, reboot to apply! New pubkey: <hex>` or `Error, bad key`. EmberMesh checks that the public half matches **(EM)** |
| `get lat`, `get lon`, `set lat <deg>`, `set lon <deg>` | Stored position. `set` takes a number in range or `default`, else `Error: range -90 to 90, or default` or `Error: range -180 to 180, or default` and the position stays |
| `get guest.password`, `set guest.password <pw>` | Guest password. A non-empty one equal to the admin or read-only password replies `Error, must differ from admin and ro passwords` |
| `get ro.password`, `set ro.password <pw>`, `set ro.password` | Read-only password (repeater and sensor logins get the read-only role; the room server keeps it unused). `> <pw>`; `OK`. With no value it is cleared (read-only logins off). A non-empty one equal to the admin or guest password replies `Error, must differ from admin and guest passwords` |
| `get owner.info`, `set owner.info <text>` | Use `\|` for a newline |
| `get allow.read.only`, `set allow.read.only <on\|off>` | Room server only. On: anyone can log in as a read-only guest. After 4 wrong passwords in 180 seconds no password is checked until the time is over: a login gets guest rights, also with the right password. Admins and members the room knows keep their rights. If someone keeps sending wrong passwords, this goes on for as long as they do. The way out: add the key with `setperm <pubkey hex> 3` (admin) or `2` (member), on the local console or from an admin the room knows **(EM)** |
| `get tz.offset`, `set tz.offset <-12..14>` | Display time zone in hours. Companion: any number in range, `OK`, else `Error, must be from -12 to +14`; shown as set (`> 5.3`, `> 5.75`). Other roles: whole quarter hours (`5.75`), `OK - tz.offset=5.75`. Display only; the clock stays UTC. On the T-Deck companion it also sets the screen's time zone to "Manual offset" (see [differences.md](differences.md)) |
| `get bootloader.ver` | The UF2 bootloader's version token, for example `> 0.9.2-OTAFIX2.3-BP1.4` or `> gdfu-<version>`, or `> unknown` if the board has none (nRF54L15, ESP32-S3) or the bootloader's version text is not found |
| `get ota.ap`, `set ota.ap <open\|password>` | **(EM)** ESP32-S3 repeater and room server with the hotspot only; elsewhere, also on the `repeater_uplink` and `room_server_uplink` images (no hotspot), `??: ota.ap` and `unknown config: ota.ap ...`. Whether the OTA hotspot is open (default) or WPA2 with a new key for each `start ota`, shown in its reply. `> open` or `> password`; `OK - ota.ap=<value>`; any other value: `Error: must be open or password`. See [ota.md](ota.md#protect-the-hotspot) |

## Power and battery

| Command | Reply or effect |
|---|---|
| `get pwrmgt.support` | `> supported` or `> unsupported` |
| `get pwrmgt.source` | `> external` or `> battery` |
| `get pwrmgt.bootmv` | `> <mV> mV` |
| `get pwrmgt.bootreason` | `> Reset: <cause>; Shutdown: <reason>`. A release panic shows as `SOFTWARE (panic: fault)`; the MPSL assert, SDC fault, bond erase and entropy failure have their own labels **(EM)** |
| `get lowbatt`, `set lowbatt <on\|off>` | Repeater, room server and sensor. [Low-battery mode](#low-battery-mode): `> off, eco 3300 sleep 3200 resume 3600 mV, now 3912 mV`, with `, eco` at the end while a low battery holds the node in eco. `OK - lowbatt is now ON`; `Error: must be on or off`; `Error: this board has no battery reading` |
| `set lowbatt.mv <eco> <sleep> <resume>`, `set lowbatt.mv default` | The limits, in mV **per cell**: `OK - eco 3300 sleep 3200 resume 3600 mV`, or `Error: <eco> <sleep> <resume> mV, 2100-4200, sleep < eco < resume` |
| `get eco`, `set eco <on\|off>` | Eco by hand: `> on`, `> off` or `> on (low battery)`. `OK - eco is now ON`, `OK - eco is now OFF`, or `OK - eco stays on: low battery` |
| `get adc.multiplier`, `set adc.multiplier <0\|100-30000>` | Battery ADC multiplier. `0` uses the board default. **Companion** (MeshCore 1.19): `> <x.xxx>`, `set adc.multiplier <0-10>` replies `OK - multiplier set to <x.xxx>`, `OK - using default board multiplier`, `Error, must be from 0 to 10` or `Error: unsupported`. **No board applies a multiplier yet:** these commands, `target` and `full` included, answer with an error and change no reading |
| `set adc.multiplier target <mV>` | Calibrate against a voltage you measured, 3000-4400 mV |
| `set adc.multiplier full` | Calibrate against the 100% point on a full charge |
| `get fan` | LilyGo T-Beam 1W only: `> <mode> <temp>C fan=<on\|off> cd=<s>s`, for example `> auto 31.4C fan=off cd=0s`. `<temp>` is the PA thermistor's reading, `n/a` while there is no plausible one; `cd` is the seconds of fan run left after a transmission. Other boards answer as for an unknown setting |
| `set fan <on\|off\|auto>` | T-Beam 1W only: the PA fan always on, always off, or by temperature (`auto`, the default). Saved. `OK - fan <mode>`, or `Error: fan must be on, off, or auto`. From 65 °C (until 60 °C) the fan runs in every mode, `off` included |
| `set fan.lo <C>`, `set fan.hi <C>` | T-Beam 1W only: in `auto`, the fan starts at `fan.hi` (default 36) and stops below `fan.lo` (default 30); a transmission runs it only when the PA is at `fan.lo` or above, then for 15 s more. Saved. `OK - fan.lo <C>`, `Error: fan.lo must be 0..100 and < fan.hi`; `OK - fan.hi <C>`, `Error: fan.hi must be > fan.lo and <= 120`. There are no getters for `fan.lo` and `fan.hi` (as in MeshCore): `get fan` shows the mode, the temperature, the fan state and the cooldown |

### Low-battery mode

For a repeater, room server or sensor on a battery, such as one with a solar panel. Off by default;
switch it on with `set lowbatt on`. The node reads its battery every 31 seconds, and three readings
in a row make a change. All limits are for one cell, also on a board with two cells in series.

- **Eco**, below 3300 mV: the LEDs and the GPS are off, and a repeater stops repeating. The radio
  still listens, so you can log in and send commands. No setting is changed. The node is back to
  normal from 3600 mV. `gps on` and `gps period` in eco are saved and act when eco ends; `gps once`
  replies `Error, gps is off`.
- **Hibernate**, below 3200 mV: the node restarts and stays down with its radio off. **It cannot be
  reached over the air.** It reads the battery every 10 minutes and starts again from 3600 mV. You
  can start it on the spot:
  - nRF52840: connect USB power, or press the reset button.
  - nRF54L15: press the reset button. USB power does not start it: this chip cannot see it.
  - ESP32-S3: press its button (GPIO0, often marked BOOT or USER).

  A button starts the node once, whatever the battery. If the battery is still low, the node goes
  down again after about a minute; `set lowbatt off` in that time keeps it up.
- The node does not hibernate while an ESP32-S3 is in OTA mode or takes an upload.
- With external power the mode does nothing, on a board that can see it. An nRF52840 can. An
  nRF54L15 cannot: it goes by its battery, also with USB connected. An ESP32-S3 sees only a USB host,
  such as a computer, not a charger. The Heltec V3 does not see that either.
- `set eco on` puts the node in eco by hand, on every board. It ends with `set eco off`, or by itself
  once the battery has been below the resume limit and has recovered.

**Choose the limits with care.** Anyone with admin rights can set them. With a resume limit near
4200 mV a node that hibernates stays silent until its cell is almost full, and with a worn cell or a
charger that stops earlier it may never get there. After such a mistake, start the node on the spot
as above and correct the limits.

**Set the clock of an ESP32-S3 after a hibernation.** Its clock stands still while it sleeps, so it
is behind afterwards. Until the clock is right, somebody who recorded an admin command in that time
could send it again and the node could take it.

A node that cannot read its battery, or reads less than 2000 mV per cell, never hibernates. The mode
needs a battery reading: the XIAO ESP32-S3, the RAK3112 and the Station G2 have none.

Do not update an ESP32-S3 node on a low battery: a new version has to run for a minute before the
node keeps it, and one that hibernates before that goes back to the version before.

## Statistics and logging

| Command | Reply or effect |
|---|---|
| `stats-core` | **Local only.** `{"battery_mv":..,"uptime_secs":..,"errors":..,"queue_len":..}` |
| `stats-radio` | **Local only.** `{"noise_floor":..,"last_rssi":..,"last_snr":..,"tx_air_secs":..,"rx_air_secs":..}` |
| `stats-packets` | **Local only.** `{"recv":..,"sent":..,"flood_tx":..,"direct_tx":..,"flood_rx":..,"direct_rx":..,"recv_errors":..}` |
| `log start`, `log stop`, `log erase` | Repeater and room server: start or stop the packet log, or erase it. `   logging on`, `   logging off`, `   log erased`. A remote admin can run all three. Logging is off after every boot. Other roles reply the same but write nothing |
| `log` | Repeater and room server, **local console only**: prints the packet log, then `   EOF`. A remote `log` replies `Unknown command`. On the other roles it prints only `   EOF` |
| `get meshtimesync`, `set meshtimesync <on\|off>` | Correct the clock from signed adverts heard on the mesh. Default off. `get` prints the full evidence table on the local console only |

The packet log is kept in two files of 8 KiB each, so it holds about 16 KiB; when both are full,
the oldest is dropped. The log is written to flash in batches, never closer than 30 s apart, so a
power cut can lose the last minute. Details: [differences.md](differences.md#cli). **(EM: ZephCore
writes no log file)**

## GPS

On boards with a GPS (Heltec T1, T096 and T114, LilyGo T-Echo and T-Deck, Seeed T1000-E, SenseCAP Solar Node P1, Wio Tracker L1, WisMesh Tag, ThinkNode M3, ThinkNode M1 V1.0, T-Echo Lite with the GPS module). Without one: `Error, gps provider not found` and
similar. The replies are MeshCore 1.19's, and the GPS guard's are ZephCore 1.18.3's. **(EM: the
GPS guard is on by default, where ZephCore's release builds leave it out; see
[differences.md](differences.md#gps-guard-zephcore-1183), also for what the receiver driver
approximates)**

| Command | Reply or effect |
|---|---|
| `gps` | `> on, <active\|waiting\|inactive>, <n> sats <age> ago\|no fix, periodic (<s>s)\|continuous`, or `> off, <mode>` |
| `gps fix` | `> Fix (<n> sat): <lat>, <lon>` for a live fix, `> Fix <age> ago (<n> sat)[, acq <t>]: <lat>, <lon>`, or `> No fix[, acq <t>]` |
| `gps once`, `gps once -s` | One acquisition, whatever the GPS was doing: `OK - turning on and acquiring`, `OK - waking gps`, `OK - gps already on`, or `Error, gps once not supported` |
| `gps period`, `gps period <n>[s\|m\|h\|d]` | Seconds between fixes (a pref of its own, `gps.period`; `set gps duty` sets the same interval): `> <s>` or `> 0 (continuous)`. Setting it also turns the GPS on; `Error, invalid gps period` |
| `gps firstfix`, `gps firstfix <n>[s\|m\|h\|d]` | How long a cold start may search (at most a day): `> <s>`, `> 0 (no limit)`; `OK`, `Error, invalid first fix timeout`. Saved |
| `gps fix_stats` | `> ttf:<last>/<longest> ok:<n> miss:<n>`: times to first fix (`-/-` before the first) and the windows in a row with and without a fix |
| `get gps` | `> on state=<..> sats=<n> fix=<n>s ago lat=<..> lon=<..>`, `> off`, `> not found` |
| `gps on`, `gps off` | Switch the receiver. Saved. `OK`, or `Error, gps toggle not found` |
| `gps sync` | Take a fresh fix now if the GPS is on. `OK`, also with the GPS off |
| `gps setloc` | Store the last fix as the node position. `OK` |
| `gps guard` | The GPS guard's view of the fix and of the GPS time: `> off`, or `> <fix> time <time>[ ALERT gps-clk <+-s>s <m>m]`. `<fix>`: `no fix`, `no fix <n>sat`, `rej <why>[ <km>km]` (`coord`, `sats`, `hdop`, `fence`, `jump`), `settle <n>/5`, `ok <n>sat`. `<time>`: `-`, `ok <+-s>s`, `ok manual`, `wait` (no current trusted fix), `rej <why>[ <s>s]` (`nofix`, `range`, `step`; `step` also for a time beyond the drift allowed since the last GPS set). Without a GPS `Unknown command`; with one that did not answer `Error, gps guard not supported` (also for the commands below) |
| `gps guard on`, `gps guard off` | Switch the guard. Saved (`gps.guard`). `OK` |
| `gps guard accept` | Set the clock from the current trusted fix after a `gps-clk` alert: `OK - clock set from GPS`, `Error, no time alert`, `Error, no current trusted fix with the alerted time`. **(EM)** The clock is set at the next GPS poll; a `time` or `clock sync` before then voids the accept |
| `gps fence`, `gps fence <m>` | How far a server's fix may be from its configured position (0 = no fence, at most 20000000): `> <m>`; `OK`, `Error, invalid fence`. Saved (`gps.fence`) |
| `gps ref` | The fence's centre: `> <lat>, <lon>`. A repeater, room server or sensor follows `set lat`, `set lon` and `gps setloc`; a companion has none (`> 0.000000, 0.000000`) |
| `gps advert [none\|share\|prefs]`, `get advert.loc`, `set advert.loc <none\|share\|prefs>` | What position adverts carry. `OK`, `Error, invalid policy` |
| `gps diag`, `get gps diag`, `set gps diag <0\|1\|on\|off>` | Receiver diagnostics. `set` is not saved |
| `get gps duty`, `set gps duty <sec\|default>` | Seconds between fixes. 0 is always on; 10 to 604800 otherwise |
| `get gps standby`, `set gps standby <sec\|default>` | Duty intervals up to this keep the module's state; longer ones power it off. Default 3600 **(EM: standby is always a full rail power-off on the T1, T-Echo and T-Echo Lite; the ThinkNode M1 only has a standby line, and its receiver may ignore it; the Wio Tracker L1 and ThinkNode M3 have no GPS power switch that is used and only enter standby)** |
| `sensor list [<n>]`, `sensor get <key>`, `sensor set <key> <value>` | Custom sensor settings. The one setting is `gps` |

## LEDs, buzzer and display

| Command | Reply or effect |
|---|---|
| `get leds`, `set leds <on\|off>` | Master LED switch |
| `get leds.radio`, `set leds.radio <tx\|rx\|all\|off>` | Radio activity LED. Adds `(no radio LED on this board)` where it does not exist |
| `get leds.hb`, `set leds.hb <all\|hb\|unread\|off>` | Heartbeat LED. Adds `(no heartbeat LED on this board)` |
| `get leds.brightness`, `set leds.brightness <0-100>` | Percent; `%` accepted |
| `get buzzer`, `set buzzer <on\|off>` | On boards with a buzzer (Heltec T1, ThinkNode M1). Companion (MeshCore 1.19): `> on`, `> off`; `OK`, `Error: state must be on or off` |
| `get buzzer mode`, `set buzzer <0\|1\|2\|3\|vibrate\|sound\|default>` | **(EM)** Four modes: 0 silent, 1 sound and vibration, 2 vibration, 3 sound; `> <n> (<name>)`. Modes 2 and 3 need a vibration motor; the T1 and the ThinkNode M1 have none: `Error: no vibration motor on this board - use 0 or 1` |
| `get ble.name`, `set ble.name [<name>]` | Companion. The Bluetooth name: `> <name>`, or `> MeshCore-<node name>` when none is set. `set` replies `> BLE name is now <name> (reboot to apply)`; with no name `> BLE name reset to MeshCore-<node name> (reboot to apply)`; `Error, bad chars` for `[ ] \\ : , ? *`. Advertised as set, with no prefix |
| `get display.rotate`, `set display.rotate <0\|1>` | Panel rotation, applied live. `Error: no display` and `Error: this panel cannot rotate` where it does not apply |
| `get input.rotate`, `set input.rotate <0\|1>` | Swap button/joystick axes |

`screen.wake` is in [Companion-only extras](#companion-only-extras).

## Companion-only extras

Local only, from USB or the app's CLI. Each `set` is saved.

| Command | Reply or effect |
|---|---|
| `help`, `?` | Lists these commands |
| `get v.contact`, `set v.contact <on\|off\|1\|0>` | The virtual contact (v-contact). `v.contact: on` or `v.contact: off`; `OK - v.contact on` or `OK - v.contact off`; any other value: `ERROR: use on\|off\|1\|0`. Default on |
| `get contacts.overflow`, `set contacts.overflow <on\|off\|1\|0>` | **(EM)** T-Deck on-device UI image only: keep the contacts that do not fit the table on the microSD card (see [differences.md](differences.md#keeping-extra-contacts-on-the-card-opt-in-off-by-default)). `contacts.overflow: on` or `contacts.overflow: off`; `OK - contacts.overflow on` or `OK - contacts.overflow off`; any other value: `ERROR: use on\|off\|1\|0`. Default off. Applies at once. Other companion images accept and save it but have no card store, so it does nothing there |
| `get v.batteryalert`, `set v.batteryalert <mV\|0\|default>` | Low-battery alert threshold. `v.batteryalert: off`, `v.batteryalert: <mV> mV` or `v.batteryalert: default (<mV> mV)`; `set` replies `OK - v.batteryalert off`, `OK - v.batteryalert <mV> mV` or `OK - v.batteryalert default (<mV> mV)`. 1-5000 mV, 0 off; anything else: `ERROR: use 0 (off), 1-5000 mV, or default`. The default is 200 mV above `autoshutdown`, or 3500 mV without one. **(EM)** The LilyGo T-Beam 1W reports two cells in series (6000 to 8400 mV), so its limit is 10000 mV and its default 7000 mV |
| `get screen.wake`, `set screen.wake <on\|off\|1\|0>` | **(EM)** Companions with a screen that a message wakes or redraws (Heltec T1, Heltec T096, LilyGo T-Deck, LilyGo T-Echo, ThinkNode M1, T-Echo Lite): whether it does. On the e-paper boards, `off` also stops the redraw while the front light is off, and overrides "Msg light" (see [differences.md](differences.md)). `screen.wake: on` or `screen.wake: off`; `OK - screen.wake on` or `OK - screen.wake off`; any other value: `ERROR: use on\|off\|1\|0`. Default on. Applies without a reboot. The T1, T096 and e-paper boards also have it on their Msg wake page, the T-Deck in Settings ("Wake on message"). Elsewhere: replies as an unknown config |
| `get autoshutdown`, `set autoshutdown <mV>` | Low-battery power-off threshold. 0 is off. Default 3200 mV on nRF52 boards. Absent on a build without auto-shutdown |
| `get wifi.*`, `set wifi.*` | Companions with WiFi only (the boards are in [companion-wifi.md](companion-wifi.md)): `set wifi.ssid`, `set wifi.pwd`, `get wifi.pwd`, `set wifi.clear`, `get`/`set wifi.enabled`, `get wifi.ssid`, `get wifi.status`, `get wifi.ip`. Changes apply at the next reboot. A name over 32 bytes replies `Error: SSID must be 1-32 characters` (an empty one still clears it), a password that is neither empty nor 8 to 63 bytes `Error: password must be 8-63 characters`; nothing is saved then. In the app CLI over WiFi (TCP), `get wifi.pwd` replies `> Err - not available over WiFi`. **(EM)** `get wifi.keyexport` (`> 0` or `> 1`) and `set wifi.keyexport <0\|1>`: whether an app over WiFi may export the private key ([the risk](companion-wifi.md#apps-that-need-the-private-key)). Default 0. Applies at once. Cannot be turned on while a WiFi change waits for a reboot (`Err - WiFi settings changed, reboot first`). Turns itself off when a remote contact or a WiFi app changes the network. `> wifi.keyexport is now 1. Warning: anyone who can reach the WiFi port can copy the private key. Network: <name>` or `> wifi.keyexport is now 0`; any other value: `ERROR: use 0\|1`; over WiFi: `Err - not available over WiFi`. Elsewhere: replies as an unknown config |

### The v-contact

With `v.contact` on, the phone app lists a contact named `v` plus the node's name (for a node named
`Hill`, `vHill`). Open a chat with it and type any CLI command from this page as a message. The
reply comes back as a message. Replies longer than 150 bytes arrive as several messages.

The same contact delivers the node's own notices:

- **Battery alert.** When the battery falls to the `v.batteryalert` threshold, the node sends a
  notice. Set the threshold with `set v.batteryalert <mV>`; `0` turns it off and `default` uses
  the board's default. There is no notice while the board sees external power. Most ESP32-S3
  boards cannot see it, so there the notice can also come while a low battery charges.
- **Low-battery power-off.** Before the node powers off at the `autoshutdown` threshold, it sends
  a notice. With the app connected, it powers off about 3 s later so the app can fetch it.
- **Restart.** After a restart the node says why, using the labels of `get pwrmgt.bootreason`.

Turning `v.contact` off removes the contact from the app. A `get prv.key` run in the v-contact
chat leaves the key in the message history and the node's offline queue: use USB instead.

## Damaged packets

**(EM)** Companion only. When a radio frame arrives with a failed payload check (CRC), the node
normally throws it away. With `dmg` on, it tries to read plain text out of such frames, using
keys it already holds, and shows what it reads in a channel called `Damaged`. It is off by
default. It never acks, forwards or changes contacts: a damaged frame is not passed to the
mesh at all. How this differs from FluxCore's `dmg`: [differences.md](differences.md#cli).

Local only, from USB or the app's CLI. Each `dmg on`, `dmg off` and `set dmg.all` is saved, as
the key `zc.dmg` in `prefs.json`. That key is written whenever its value is not 0, that is while
`dmg` is on or `dmg.all` is set (even with `dmg` off); with both off it is left out.

> **Warning.** Text in the Damaged channel can be forged or replayed by anyone who recorded
> earlier messages, even without your keys. Never act on it.

### Set up

1. In the phone app, create a channel named exactly `Damaged` (capital D, nothing else) with a
   private key. Do not use a hashtag channel (`#damaged`) or the public channel: others hold
   those keys, and a channel with them is refused.
2. Make sure the node's clock is set (the app sets it when it connects).
3. Run `dmg on`.

Without a valid `Damaged` channel, `dmg on` still replies `OK`, but results are only counted
(`get dmg` shows `chan=none`) and logged (`get dmg.log`); nothing is shown in the app and no
repair is tried. Messages arrive quietly: the T1 and T-Echo screens do not announce them as new
mail.

### Commands

| Command | Reply or effect |
|---|---|
| `dmg on` | `OK`. Starts keeping damaged frames (a frame left in the radio from before is dropped first). Read the warning above first |
| `dmg off` | `OK`. Stops, and drops held messages and a frame waiting in the radio. Counters and the log stay |
| `dmg reset` | `OK`. Clears the counters, log, source counts, held messages and the list of messages already seen. On or off stays as it was |
| `set dmg.all on\|off` | `OK`. Also `1` or `0`. Any other value: `ERROR: use on\|off\|1\|0`. Default off. See [dmg.all](#dmgall) |
| `get dmg` | `> off`, or `> on all=<on\|off> chan=<index\|none> crc=<n> read=<n> shown=<n> fixed=<n> hidden=<n> merged=<n> dropped=<n> unfinished=<n>` |
| `get dmg.from` | `> none`, or the sources: `> @Alice=3 #public=5 ?=2`. Up to 8 sources; a long reply is cut with `...` |
| `get dmg.log` | `> none`, or the last 8 results, newest first: `> 12s #public 4/5 dmg, 40s @Alice 3/3 dmg+`. A long reply is cut with `...` |

A `dmg` line can carry a tag, as other commands do: `ab|get dmg` is answered `ab|> on ...`.

**Bench only: `dmg.test`.** On an image built with `cargo xtask build <board> companion --dmg-test`
(nRF52840 companions only; never released), while `dmg` is on, a share of the clean frames the
radio receives is corrupted (4 to 8 bits flipped in a run of 5 bytes) and handed to recovery as
if its CRC had failed, instead of being delivered. This tests recovery on hardware. `set dmg.test
<0-100>` sets the share in percent (default 33; anything else: `ERROR: use 0-100`; `OK` otherwise),
and `get dmg.test` answers `> <percent>% corrupted <count>`. Local only. On every other image
both lines are unknown commands. The count is separate from the radio's receive-error count.

`get dmg` counters, all since boot or the last `dmg reset`:

| Counter | Meaning |
|---|---|
| `chan` | Index of the `Damaged` channel in the app's list, or `none` |
| `crc` | Damaged frames received |
| `read` | Frames that read as text under a key the node holds (a copy joined to a held message counts) |
| `shown` | Messages delivered to the `Damaged` channel |
| `fixed` | Blocks repaired by the bit-flip search |
| `hidden` | Copies and messages not shown because an intact copy arrived, or the message was already shown |
| `merged` | Copies merged into a message being held |
| `dropped` | Messages not shown because more than 6 came within a minute |
| `unfinished` | Messages shown before their single-block repair search had finished (the hold ran out, see below) |

`get dmg.from` lists who the text came from: `@<contact>` for a direct message, `#<channel>` for
channel text, and `?` for frames that could not be read (no key fits, not plain text, a
timestamp out of range, or the clock not set). `get dmg.log` shows, for each result, its age,
the source, how many blocks were readable out of the total (`4/5`), and `dmg` or `dmg+`. It
holds no message text.

### What is recovered

- **Plain text only.** Direct messages to you, and plain text in a channel. Commands, CLI data
  and signed messages are skipped.
- **Readable blocks.** The text is encrypted in 16-byte blocks, and a bit error spoils only its
  own block. Each block that reads as text is kept. A block that does not is shown as `▒▒▒▒`.
  Example: `dmg @Alice: hello▒▒▒▒ world`.
- **Merged copies.** Copies of one message heard through different repeaters are merged block by
  block. The node holds a message for 8 s to wait for more copies, then shows it. If one copy's
  2-byte message check was damaged, the check of a later copy of the same transmission is tried
  too.
- **Rare single-block repairs.** If exactly one block is unreadable, the node tries every 1-bit and
  2-bit change of it and keeps one that also passes the message check. Radio errors often damage
  several neighbouring bytes, so this seldom succeeds. Merging copies helps more. The search is
  paced (about 6.6 s for one block) so it cannot tie up the node; while it runs, the message is
  held for up to 16 s instead of 8 s. A message still unrepaired then is shown as it is and
  counted as `unfinished`.

Each message starts with a label:

| Label | Meaning |
|---|---|
| `dmg` | Not verified. Some blocks may be missing, and nothing vouches for the text |
| `dmg+` | The 2-byte message check (the same one a normal message passes) matched. It is still not a full check, and can be a replay of an older message |

### dmg.all

By default the node tries only keys whose one-byte hash matches the frame, and only direct
messages addressed to it. With `dmg.all` on, it also tries keys whose hash does not match (the
hash byte itself may be the damaged part), and direct messages with any destination hash. It
tries every channel and every contact whose shared key is already cached, at most 64 keys for one
frame. It never computes a new shared key.

### Limits

- The node's clock must be set. With no clock, every damaged frame is counted and none is read.
- Only messages stamped within the last 24 hours (and up to 1 hour ahead) are read.
- At most 6 messages are shown a minute. The rest count as `dropped`.
- A damaged copy is hidden once an intact copy of the message arrives, before or after it. A
  damaged direct message stamped at or before the newest intact one from that contact is hidden
  too.
- Recovery is a best effort. A damaged header, path or hash gives noise, which is not shown.

## Find me

**(EM)** Companion only. Makes a lost companion beep and flash, and lets a second companion
trigger that over the mesh and read how well it heard the reply. On every other role these
commands reply as unknown commands. Why they exist and how they differ from FluxCore's:
[differences.md](differences.md#cli).

Two nodes are involved:

- The **lost node** sounds the alert. You prepare it before it is lost: put the finder on its
  allow list.
- The **finder** sends the request and shows the reading.

Each must have the other as a contact.

### Alert on this node

| Command | Reply |
|---|---|
| `find me` | Alert for 120 s. `> on left=<s>s` |
| `find me <1-600>` | Alert for that many seconds. `> on left=<s>s`. Any other value gives `Error: range 1-600` |
| `find me stop` | `> off` |

A new `find me` never shortens a running alert: the alert ends at the later of the old end and the
new one. A press on any button also stops it (see [What the device does](#what-the-device-does)).
A reboot, power-off or flat battery ends it too.

### Find another node

| Command | Reply |
|---|---|
| `find beep <name\|hex>` | `OK`. Sends a `find me` (120 s) to that contact |
| `find stop <name\|hex>` | `OK`. Sends a `find me stop` |

`<name>` is the contact's exact name. `<hex>` is the start of its public key, at least 8 hex
digits, an even number. If no contact has that name, the argument is tried as a key. Errors:
`Error: contact not found`, `Error: ambiguous name`, and `Error: send failed` when the message
could not be sent.

`OK` means the request was sent, not that the lost node answered. Read the answer with
`get find.last`. The finder waits 60 s for it.

A tagged line works as for other commands: `ab|find me` is answered `ab|> on ...`.

### Read the state

| Command | Reply |
|---|---|
| `get find` | `> off allow=<n>` or `> on left=<s>s allow=<n>`. `allow` is the size of the allow list |
| `get find.allow` | `> none`, or `> <name>,<name>,...`. A key that is not a contact any more shows as 16 hex digits. A long list is cut with `...` |
| `get find.last` | `> none`, or the last reading, below |

`get find.last` looks like this:

```
get find.last
> Bob on left=118s out=-92/5.50 back=-88/3.00 hops=0/0 trend=closer age=3s
```

| Field | Meaning |
|---|---|
| `Bob` | The contact (hex if it is not a contact any more) |
| `on` or `off` | Whether the lost node's alert was running when it replied |
| `left=<s>s` | Seconds of alert it had left; 0 when off |
| `out=<rssi>/<snr>` | Your request as the lost node heard it: RSSI in dBm, SNR in dB. `?/?` if unknown |
| `back=<rssi>/<snr>` | Its reply as you heard it |
| `hops=<out>/<back>` | Hops on each leg. `0` is direct radio contact. `?` is unknown |
| `trend=` | `first`, `closer`, `farther`, `steady` or `n/a`. See [Judge the distance](#judge-the-distance) |
| `age=<s>s` | Seconds since the reply arrived. If no reply comes, the old reading stays and `age` grows |

### Who may trigger it

On the lost node, a contact can send `find me` (and `find me stop`) in two ways:

- **On the allow list.** The contact may run `find me` and `find me stop`, and nothing else. Any
  other command from it goes to the app as a message, as for any contact.
- **With the remote-CLI permission.** The contact may run every command a remote companion
  contact can run (see [Local and remote](#local-and-remote)), and also `find me`, `find beep`,
  `find stop`, `get find*` and `set find.*`.

Anyone else gets no alert and no reply; the request goes to the app as a message.

| Command | Reply |
|---|---|
| `set find.allow <name\|hex>` | `OK`, or `Error: contact not found`, `Error: ambiguous name`, `Error: list full` |
| `set find.deny <name\|hex\|all>` | `OK`, or `Error: not in list`. A hex key of 8 digits or more removes an entry whose contact was deleted |

The list holds 8 contacts and is saved in `/find_acl`. If that file cannot be read, the list is
empty and remote finding is off. Allow only contacts you trust: anyone on the list can make the
node beep and flash for up to 10 minutes at a time and learns the signal strength of your node.

A request is dropped, with no reply, if its timestamp is not newer than the contact's last
accepted one. A finder whose clock went backwards is ignored until its clock passes that
timestamp; the app sets the clock when it connects.

Once the lost node's clock is set, it also drops a `find me` whose timestamp is more than
5 minutes from its own clock. This limits replays of a recorded request after a reboot, when
the list of last accepted timestamps is empty. Keep the finder's clock right: set it from the
app, or GPS.

**Stopping it on the device.** After the owner stops the alert (a button press, or `find me stop`
on the node's own console or app), a `find me` from a contact on the allow list is answered
`> off ...` but does not sound for 5 minutes. A `find me` given on the node itself ends that
pause, and a contact with the remote-CLI permission is not held. To stop a contact that keeps
starting the alert, remove it: `set find.deny <name>`. A failed write of `/find_acl` is retried
until it succeeds, so a removal survives a reboot.

### How to send these commands

The stock MeshCore app cannot send CLI text to a contact. Use one of these instead:

- The CLI of an EmberMesh companion (USB console, or the app's CLI on that companion): run
  `find beep <name>` there.
- meshcore-cli's `cmd`, to send the line `find me` to the contact as a CLI command.

The lost node's reply comes back to the finder as a normal CLI-data message, so the app also
shows it.

### What the device does

| Board | Buzzer | LED | Screen |
|---|---|---|---|
| Heltec T1 | Three 2700 Hz beeps every 2 s, **even when the buzzer is muted** | Strobes 150 ms on, 350 ms off | Full-screen "FIND ME" with the seconds left, backlight held on |
| LilyGo T-Echo | None | Strobes | "FIND ME" overlay, drawn once and cleared at the end, front light on |
| Elecrow ThinkNode M1 | As the T1, on its passive buzzer | Strobes | As the T-Echo |
| LilyGo T-Echo Lite | None | Strobes | As the T-Echo, but no front light |
| Other nRF and ESP32-S3 companions | None | Strobes, on the board's heartbeat LED | None |

- The LED strobe replaces the heartbeat and the message flash, and **shows even with LEDs off**
  (`set leds off`). On a board where one LED also shows transmit, a transmit still lights it.
- On the boards with a screen, any button press stops the alert, and the press does nothing else.
- The alert also ends when its time is up, on `find me stop`, and on reboot, power-off or a flat
  battery (as soon as the node decides to power off).

### Judge the distance

The reading tells you warmer or colder. It does not give a distance, and no command prints
metres.

- **Trend only on direct links.** `trend` is computed only when both legs are direct (`hops=0/0`),
  from the mean of the two RSSIs. A change of 3 dB or more from the previous reading of the same
  contact is `closer` or `farther`; less is `steady`; the first direct reading is `first`. Through
  a repeater the reading belongs to the repeater, so `trend=n/a`, and the next direct reading
  starts again at `first`.
- **Take 3 or more samples.** One reading says little. A body, the antenna's angle or a wall moves
  RSSI by 10 dB or more. Run `find beep`, wait for `get find.last` to change (its `age` resets),
  and repeat.
- **Turn while you sample.** Turn on the spot between readings, or step a few paces, and compare
  the trend. Move toward the direction where it says `closer`.
- Trust RSSI over SNR. SNR stops rising when you are close.
- Only in free space does 6 dB mean about half or double the distance. Indoors it does not.

## Crypto policy (experimental)

**(EM)** Only on a companion built with `cargo xtask build <board> companion --crypto-v2`, an
experimental bench image. Every other image, and every other role, answers these lines as unknown
commands. The console and the app's CLI only: a remote contact never reaches them. What v2 is, and
what it does and does not protect: [differences.md](differences.md#experimental-crypto-v2-bench-image-only).

Each contact and channel has a policy:

| Policy | Sends | Accepts |
|---|---|---|
| `legacy` (default) | v1 | v1 and v2 |
| `v2` | v2 | v1 and v2 |
| `v2only` | v2 | v2 only |

| Command | Reply |
|---|---|
| `get crypto` | `> none`, or `> <peer>=<policy>,...` for every stored entry. A channel shows as `#<name>`; a key that is no contact or channel any more as 16 hex digits (a channel as `#` and 16 hex digits). A long list is cut with `...`. While the file is damaged: `> damaged file: set crypto reset starts empty` |
| `get crypto <contact>` | `> legacy`, `> v2` or `> v2only` |
| `set crypto <contact> legacy\|v2\|v2only` | `OK`, or `Error: contact not found`, `Error: ambiguous name`, `Error: not a chat contact`, `Error: list full`, `Error: policy is legacy, v2 or v2only` |
| `get crypto.ch <channel name\|index>` | `> legacy`, `> v2` or `> v2only` |
| `set crypto.ch <channel name\|index> legacy\|v2\|v2only` | `OK`, or `Error: channel not found`, `Error: ambiguous name`, `Error: list full`, `Error: policy is legacy, v2 or v2only` |
| `set crypto <contact\|hex> clear` | `OK`, or `Error: not in list`, `Error: ambiguous name`. Drops the entry (the contact is then legacy, not pinned). A hex key prefix (8 to 64 digits) that names no contact drops the entries starting with it |
| `set crypto.ch <channel name\|index\|#hex> clear` | `OK`, or `Error: not in list`, `Error: channel not found`. `#` and the 16 hex digits `get crypto` shows drop the entry of a deleted channel |
| `set crypto reset` | `OK`. Empties the table (every peer legacy) and saves it. The only way out of a damaged file |

- A contact is named as for `set find.allow`: its exact name, or a hex prefix of its key (8 to
  64 digits). A channel by its exact name, else by its index.
- `set crypto <contact> legacy` pins the contact: it is not upgraded again automatically.
- Only chat contacts have a policy. A repeater, room server or sensor accepts only v1, so it is
  always `legacy`: logins, requests and messages to it are sealed v1 whatever the table holds, it
  is never upgraded, `set crypto <contact> v2|v2only` on it replies `Error: not a chat contact`,
  and `set crypto <contact> legacy` replies `OK` and stores nothing (it removes an entry left from
  before). `get crypto <contact>` shows `legacy` for it.
- A legacy contact moves to `v2` by itself after a fresh direct message from it arrives under v2
  (stamped within 5 minutes of this node's valid clock, and newer than its last message). A
  channel never changes by itself. Nothing ever moves a policy down: if a contact goes back to v1
  firmware, set it to `legacy`.
- The table holds 32 entries (contacts and channels). Automatic upgrades take at most 16 of them:
  a new one evicts the oldest automatic entry, and so does a setting of yours when the table is
  full. Deleting a contact removes its entry.
- The table is saved in `/crypto_pol`. If the file is damaged it loads empty, every peer is legacy
  (a `v2only` peer accepts v1 again), and the boot says so on the console and through the
  v-contact. The damaged file is not overwritten: every `set crypto` but `set crypto reset` replies
  `Error: policy file damaged, set crypto reset first`, and nothing is upgraded, until you run
  `set crypto reset`.

## Observer

The observer (ESP32-S3 only) has its own small console, ported from ZephCore's observer. It does
not share the commands above: it has no `ver`, `clock`, `advert` or `set radio`. Setup steps and
what the node publishes: [observer.md](observer.md). Differences from ZephCore's observer:
[differences.md](differences.md#observer).

Replies print as `  -> <reply>`. Commands are case-sensitive. A line holds at most 255
characters. An unknown command replies `ERR unknown command (type 'help')`, an unknown `get` key
`ERR unknown key: <key>`, and an unknown `set` key `ERR unknown key`. `help` (or an empty command)
prints the banner, which lists every command.

`set` commands save at once. Changes to `wifi.*` rejoin the network, and changes to `mqtt.*`
reconnect to the broker.

| Command | Reply or effect |
|---|---|
| `set wifi.ssid <name>` | `wifi.ssid=<name> (reconnecting)`, or `ERR SSID must be 1-32 characters` (an empty name still clears it) |
| `set wifi.psk <password>` | `wifi.psk=*** (saved, reconnecting)`. An empty value means an open network. Else 8 to 63 bytes, or `ERR password must be 8-63 characters`. **(EM: typed characters echo as `*`)** |
| `set mqtt.host <hostname>` | `mqtt.host=<hostname> (reconnecting)` |
| `set mqtt.port <1-65535>` | `mqtt.port=<n> (reconnecting)`, or `ERR port must be 1-65535` |
| `set mqtt.tls <0\|1\|2>` | `mqtt.tls=<n> (reconnecting)`. 0 off, 1 TLS without a certificate check (default), 2 TLS checked against the CA. Any other nonzero value is stored as 1 **(EM: 2 is new)** |
| `set mqtt.ca begin` | **(EM)** Clears the CA, then reads the PEM that follows, up to an empty line (lines may end in CR, LF, CRLF or a mix). ESC, Ctrl-C or the line `abort` aborts. Only certificate blocks (`-----BEGIN CERTIFICATE-----` to `-----END CERTIFICATE-----`, base64 inside) and blank lines are taken. Replies `mqtt.ca=<n> bytes (saved, reconnecting)`, or `ERR mqtt.ca too large (max 4096 bytes), CA cleared`, `ERR mqtt.ca: that is a private key, refused, CA cleared`, `ERR mqtt.ca: no PEM certificate, CA cleared`, `ERR mqtt.ca: text outside the certificate, CA cleared`, `mqtt.ca paste aborted, CA cleared`. The same on the repeater and room server uplink images, with `(saved, reboot to apply)` |
| `set mqtt.ca clear` | **(EM)** `mqtt.ca cleared (reconnecting)`. Any other argument: `ERR mqtt.ca: use begin or clear` |
| `set mqtt.user <name>` | `mqtt.user=<name> (reconnecting)` |
| `set mqtt.password <pass>` | `mqtt.password=*** (saved, reconnecting)`. Echoes `*` while typed **(EM)** |
| `set mqtt.iata <code>` | `mqtt.iata=<code> (topics updated, reconnecting)`. Letters and digits only, at most 7 characters, else `ERR iata must be letters and digits` **(EM)** |
| `set name <name>` | `name=<name>` |
| `set lat <-90..90>`, `set lon <-180..180>` | `lat=<deg>` or `lon=<deg>`, to 6 places. Out of range, or `nan`: `ERR lat must be -90..90`, `ERR lon must be -180..180` |
| `set meshtimesync <on\|off>` | `meshtimesync=<on\|off>`, or `ERR must be on or off` |
| `set freq <MHz or Hz>` | 150-960: `freq=<MHz> MHz`, else `ERR freq must be 150-2500 MHz` (above 960 and up to 2500: `150-960 MHz`, the radio's limit). Applies at once |
| `set sf <5-12>`, `set cr <5-8>` | `sf=<n>`, `cr=<n>`, or `ERR sf must be 5-12`, `ERR cr must be 5-8` |
| `set bw <index or kHz>` | Index 0-5 means 125, 250, 500, 62.5, 41.7, 31.25 kHz. `bw=<kHz> kHz`, or `ERR bw must be 7-500 kHz (or index 0-5)` |
| `get role` | `observer` |
| `get name`, `get public.key`, `get board`, `get version` | The name; the key in hex; the board name; `<version> (<build date>)` |
| `get radio` | `freq=<MHz> bw=<kHz> sf=<n> cr=<n> tx=<n>dBm` |
| `get lat`, `get lon` | The position, or `(not set)` |
| `get wifi.ssid`, `get mqtt.host`, `get mqtt.user`, `get mqtt.iata` | The value, or `(not set)` |
| `get mqtt.port`, `get mqtt.tls` | The number |
| `get wifi.status`, `get mqtt.status` | `connected` or `disconnected` |
| `get mqtt.ca` | `(not set)` or `<n> bytes` **(EM)** |
| `get meshtimesync` | The time-sync state |
| `reboot` | `OK - rebooting` |
| `start ota` | **(EM)** Opens the firmware upload page on the observer's network address: `Started: http://<address>/update`, with ` (WARNING: dev build, unsigned updates accepted)` on a dev build. `OTA already active` if it is open. `Error starting OTA: <n>` if the network has given it no address yet. No reboot. Not listed in `help`. See [ota.md](ota.md#observer) |
| `stop ota` | **(EM)** `OTA stopped`, or `OTA not active`. Not listed in `help` |
| `erase` | `File system erase: OK - rebooting`. Factory reset, including the WiFi and broker settings. The reply goes out before the format **(EM)** |

No command reads back the WiFi PSK or the MQTT password.

## Bridge

Only the repeater bridge images answer these (`repeater-bridge-rs232`, `repeater-bridge-espnow`;
setup in [bridges.md](bridges.md)). They match MeshCore's `bridge.*` commands. Every other image
answers as ZephCore does: `get bridge.type` replies `??: bridge.type` and `set bridge.delay 5`
replies `unknown config: bridge.delay 5` **(EM)**. `set` commands save at once.

| Command | Reply or effect |
|---|---|
| `get bridge.type` | `> rs232` or `> espnow` |
| `get bridge.enabled`, `set bridge.enabled <on\|off>` | `> on` or `> off`; `OK`. Default on. Anything not starting with `on` is off |
| `get bridge.delay`, `set bridge.delay <0-10000>` | `> <ms>`; `OK`, or `Error: delay must be between 0-10000 ms`. Default 500 |
| `get bridge.source`, `set bridge.source <rx\|tx>` | `> logTx` or `> logRx`; `OK`. Default `logTx` |
| `get bridge.baud`, `set bridge.baud <9600-115200>` | RS232 images only. `> <baud>`; `OK`, or `Error: baud rate must be between 9600-115200`. Default 115200 |
| `get bridge.channel`, `set bridge.channel <1-14>` | ESP-NOW images only. `> <n>`; `OK`, or `Error: channel must be between 1-14`. Default 1 |
| `get bridge.secret`, `set bridge.secret <text>` | ESP-NOW images only. `> <secret>`; `OK`. At most 15 characters. Default `LVSITANOS` |

## Not in EmberMesh

**ZC-only**: these ZephCore commands do not exist in EmberMesh, and reply as unknown commands
(`??: <key>`, `unknown config: ...`, or `Unknown command`):

- `uplink.*` on every image but the ESP32-S3 `repeater_uplink` and `room_server_uplink`. (The observer role and its WiFi and MQTT commands exist: see [Observer](#observer).)
- `get loop.wakes` and `get mem` (debug builds of ZephCore).
- `get`/`set wifi.*` (companion WiFi) on every board but the companions with WiFi (see [companion-wifi.md](companion-wifi.md)).
- `get freqerr`, `set extra.sf` and the 2.4 GHz and wide-bandwidth settings do exist as commands,
  but only an LR2021 radio acts on them. No shipped board has one.

**EM-only**: `get radio.active` and its `dc:` and `restarts` fields; `get mac.throttled` (repeater, room server, sensor: datagrams not decrypted because their source hash spent its failure budget); the `Err - radio ...` refusals on `advert`,
`advert.zerohop` and `discover.neighbors`; `get/set flood.retry`, `flood.retry.wait`,
`flood.advert.gap` and `flood.rate`, `get flood.retry.stats` and `get flood.drop.stats`; the
companion's [find me](#find-me) commands.

**A limit of the failure budget** that `get mac.throttled` counts: on a repeater, room server or
sensor, 4 messages that fail to decrypt within 5 minutes make the node ignore that sender until the
5 minutes end. It knows the sender only by the first byte of its key, which anyone can copy. So
someone in range can lock one admin or room member out, for up to 5 minutes at a time. A login still
gets through, but the commands after it do not. Forwarding goes on. It can also happen by accident:
avoid having two servers whose public keys start with the same byte.

## Defaults of a fresh node

| Setting | Value |
|---|---|
| Radio preset (not applied until you set one) | 869.618 MHz, 62.5 kHz, SF 7, CR 5 |
| TX power | 22 dBm. Heltec T096: 9. Heltec V4 and V4-R8, LilyGo T-Beam 1W: 10. B&Q Station G2: 7 |
| Admin password | a known default; the console warns while it is set. Change it |
| Guest password | empty. On a repeater, empty means open guest access; on a room server and a sensor, empty disables guests |
| Read-only password | empty (read-only logins off) |
| BLE PIN | 123456 |
| Node name | `Repeater`, `Room` or `Sensor` for those roles |
| Room server forwarding | off |
| Sensor forwarding | never |
| Repeater `loop.detect` | `moderate` |
| `flood.retry` | 1 on a companion; 0 (off) on repeater, room server, sensor |
| `flood.retry.wait`, `flood.advert.gap`, `flood.rate` | auto, 0 (off), 0 (off) |
| Repeater `filter`, `filter sweepers`, `filter rate`, `twin.guard` | on, on, on, on |
| `cad.auto`, `cad.offset`, `cad.busycap`, `cad.ceiling`, `probe.interval` | on, 0, 15, 15, 15 |
| `rxduty`, `meshtimesync` | 0, off |
| `lowbatt`, `eco` | off, off |
| `lowbatt.mv` (eco, sleep, resume) | 3300, 3200, 3600 mV per cell |
