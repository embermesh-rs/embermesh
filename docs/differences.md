# How EmberMesh differs from ZephCore and MeshCore

EmberMesh is built to behave like ZephCore: the same on-air protocol, companion (phone app)
protocol, files and CLI replies. This page is the short list of what you can observe that is
different. The full table, with a row for every difference and every hardening change, is
kept by the maintainers.

This page is for EmberMesh 1.19.0.1: based on MeshCore 1.19.0, and compared with ZephCore 1.19.2 (its conformance oracle) and, where a row says so, 1.18.3 or 1.19.1.
Where the two disagree, the rows below say which one EmberMesh follows.

Many differences only reject malformed or hostile input that honest nodes never send. They are not
listed here.

## The ones that matter most

1. **No transmit until you set a radio preset**. See [Transmit guard](#transmit-guard).
2. **Empty admin passwords are refused**, as in ZephCore 1.18.3 (`Error: empty admin password`);
   EmberMesh also refuses one of only spaces. MeshCore and ZephCore before 1.18.3 accept them,
   which gives admin to anyone. Set a real password on every repeater, room server and sensor.
3. **Remote CLI with timestamp 0 is remote.** Only the USB console (and the companion app's own CLI
   command) is local. In ZephCore and MeshCore a remote command with timestamp 0 cannot run the
   local-only commands either, but only by accident of the replay check (see
   [Misconceptions](#misconceptions)); EmberMesh refuses them by design.
4. **BLE bonds are not carried over from ZephCore.** Re-pair your phone after the upgrade. A
   factory reset erases bonds too.
5. **BLE pairing is LESC only.** Hosts that cannot do LESC will not pair.
6. **Release firmware prints nothing on a panic.** Read the cause with `get pwrmgt.bootreason`.

Defaults that are the same as in ZephCore and MeshCore, and worth knowing: the BLE PIN is `123456`;
private-key export and import are on, so with the default PIN anyone who can pair can export the
identity key. Change the PIN. (Over WiFi the export is off by default: see
[Companion WiFi](#companion-wifi).)

## Transmit guard

A node transmits only when two things hold: a radio preset was set on purpose, and the radio runs
that preset. A freshly flashed node runs the build default (869.618 MHz), which can be
illegal where you are, so it listens but does not transmit.

- Set the preset with `set radio <freq>,<bw>,<sf>,<cr>`, the app's radio settings, or the KISS
  host's `SET_RADIO`. Then reboot.
- While the guard is closed, frames are dropped and counted, `advert` returns
  `Err - radio not configured` or `Err - radio change pending, reboot to apply`, the boot console
  warns, and the T1 screen shows "TX off". Receiving stays on.
- `get radio.active` shows what the radio runs, `tx_enabled` and `tx_blocked`. `get radio` shows
  the saved preset, which can differ until you reboot.
- A node upgraded in place from ZephCore already has a preset, so it keeps transmitting, unless
  that preset is [invalid](#invalid-saved-radio-settings).
- The radio is on the air only on the settings last asked for: frequency, bandwidth, spreading
  factor, coding rate, sync word and power. At boot it waits for the saved ones and never runs the
  build default first. If the radio fails to take a setting, the node neither receives nor transmits
  and keeps trying for 3 s, then again after a pause of 250 ms that doubles each time, up to 32 s;
  after three rounds each one also starts with a reset of the radio chip. Packets to send wait
  meanwhile and may go out late. The [limits on forwards](#send-queue) hold as usual: a forward is
  dropped 30 minutes after it was due, the node's own packets never are, and forwards leave some
  places of the packet pool free. The wait does not count as a busy channel: `ref` in `get
  lbt.stats` stays, and no `streak` begins (one that was running goes on). After more than
  `cad.ceiling` of it, a packet, rarely more, can go out without a channel check and count as
  forced. A live change (`tempradio`, the app, the KISS `SET_RADIO`) works the same way, so the node
  does not go back to the old settings unless you ask for them. A packet already handed to the radio
  chip when the change comes, its channel check included, finishes on the settings it started with;
  every later one goes out on the new settings. Meanwhile `get radio.active` shows `unknown` and
  `tx_enabled=0 (settings not applied)`, and after 8 s the node sets the error flag for a radio that
  is not receiving. ZephCore logs a failed setting, goes on with whatever the radio holds, and tries
  again only at the next change or receive recovery.
- **Restart of the radio chip.** The node notices when its radio chip stops answering or loses its
  settings (a supply dip can do both). It then resets the chip and sets it up again. ZephCore does
  not check its radio chip this way.
  - *What it checks.* An SX126x must answer with a valid status, hold a register that a reset
    changes, and be set to LoRa. An LR1110 or LR2021 must answer with a valid status, and that
    status must not name a reset since the last setup. While the node listens without a pause
    (`rxduty` off), the chip must also say that it receives. If an LR1110 or LR2021 goes on naming a
    reset right after its setup, the node logs that and ignores it. It then finds a reset only while
    the chip should receive but does not say so, or when three transmits in a row fail.
  - *When.* At each noise-floor sample, and after every eighth radio event. Three failed checks in a
    row mean that the chip is not usable. The samples come once per `probe.interval`, so that takes
    up to about 40 s at the default of 15 s, and up to about 520 s at 255 s.
  - *Faster ways.* The node asks the chip once more right before a channel check and right before a
    packet goes out. A chip that was reset is then restarted at once, and the packet stays in the
    queue. An LR1110 or LR2021 also shows a reset when it is recalibrated, when it takes new
    settings and when its receiver is started. If a channel check or a transmit fails in any other
    way, the chip is checked twice right away, and restarted if both checks fail. Three radio events
    in a row without a cause to read have the chip checked at each further one. Three failed starts
    of receive in a row restart it. New settings begin with a reset if the last check failed and a
    second one fails too.
  - *Failed transmits.* Three transmits that fail in a row restart the chip, even if it passes its
    checks. Only a packet that was sent, or the restart, starts this count again.
  - *Channel probes.* If three probes in a row do not finish on a chip that passes its check, the
    chip is restarted once. If three more fail after that, the probes stop until the radio settings
    change or the chip is restarted for another reason. The log says so once. The node goes on
    receiving and sending.
  - *What it does not find.* A chip that answers correctly but hears nothing.
  - *What costs a packet.* A reset while a packet is on the air is found only when the end of the
    packet does not come, after at least 5 s, and that packet is lost. The same goes for a chip that
    is reset in the instant between the last check and the start of the packet.
  - *Pauses.* The first restart comes at once. If the chip fails again within 5 minutes, the node
    waits 250 ms before the next one, and the pause doubles each time, up to 32 s. If the chip
    answers, and was reset or failed only at transmits or channel probes, the pause stays at 1 s or
    less for the first 5 restarts. It grows past that only if no packet was sent or received since
    the first of them. A supply that is too weak to transmit would otherwise restart the chip about
    once a second for ever. The node keeps trying for as long as it takes. A chip that does not
    answer at boot is retried the same way.
  - *Meanwhile* nothing is sent, and `get radio.active` shows `settings not applied`. Afterwards it
    shows `restarts=<n> (<reason>)`. The repeater, room server, sensor and companion set the error
    flag for a radio that is not receiving. A packet that a chip in doubt refuses does not count as
    a busy channel.
  - *A reset does not cure every chip.* One that the supply dip left locked up needs its power
    removed. Until then the node keeps trying.
  - With `rxduty` on, an event line that is stuck high would have the node start its receiver again
    and again. From the third time in a row it waits 250 ms, then 500 ms, then 1 s each time.
  - When settings are applied to an SX126x, the register and the packet type are read back, so a
    silent chip does not count as configured. The register (the current limit of the PA) is also on
    the list of those the chip keeps while it sleeps, which ZephCore's is not. EmberMesh writes that
    list whole; ZephCore adds to what it reads.
- A KISS modem has no stored preset. The host must send `SET_RADIO` after every boot, or `DATA`
  frames get `TX_DONE 0`.

## Security and access

| Behaviour | ZephCore | EmberMesh |
|---|---|---|
| Empty admin password | Refused since 1.18.3 (`Error: empty admin password`) | Refused with the same reply, and a password of only spaces too; the default password prints a boot warning |
| Signing a message that starts with `embermesh-fleet/` for an app (`CMD_SIGN_FINISH`) or a KISS host (`SignData`) | Signed like any other (MeshCore too) | Refused (`ERR_CODE_ILLEGAL_ARG` to the app, which ends the signing session; `InvalidParam` to the KISS host). EmberMesh Fleet signs its messages with the node's key under that prefix, so a caller could otherwise forge them. The match is byte for byte at the start; everything else is signed as before. This does not stop a caller that can read the key itself: an app with private-key export (on by default), the console's `get prv.key`, or a backup. The refusal protects signatures only, not the key that an extension shares with another node (`shared_prk`, [extensions.md](extensions.md#a-key-shared-with-another-node)): a KISS host can compute that one from the shared secret it gets with `KeyExchange`, which is answered as before |
| Remote CLI with timestamp 0 | Never reaches the command handler on a repeater, room server or sensor (replay check; see [Misconceptions](#misconceptions)) | Runs as remote: the local-only commands answer as to any remote admin |
| Remote CLI replay (same or older timestamp, per contact) | Not checked | Refused |
| Admin traffic when the client's clock is over 1 h behind the node | Accepted | Refused until the clock syncs (repeater, room server, sensor) |
| A wrong time set by a remote admin (`time`, `clock sync`) | The clock takes it. Admins get in until a reboot; then the replay marks start at the wrong time | The clock takes it, with the same replies. The admin replay floor (the hour in the row above) goes no further than the sender's own clock, so a mistyped `time` can be put right at once, by its author or another admin (repeater, room server, sensor). Put it right before the node reboots: a node that keeps its clock over a reboot anchors the floor to the time it kept. A `time` typed on the local console moves the floor to that time |
| A time set earlier than the clock shows (`time`, `clock sync`, the app's time sync, GPS, network time, the mesh time sync) | Slewed since 1.18.3: the clock runs at 11/12 speed until it matches, so it never goes back or repeats a second; `OK - clock slewing back <n> s`. Only a time before the firmware's build day is refused (`(ERR: clock cannot go before the build day)`, `ERR: clock cannot go before the build day`, `ERR_CODE_ILLEGAL_ARG` to the app). `clkreboot` steps back at once. A reset in the middle of a slew drops the lead that was left | The same rate, replies and refusal, with these differences. (1) A reset in the middle of a slew resumes it: the retained clock keeps the lead (one extra word that older images ignore), the clock comes back showing the time it showed, and the admin replay floor is anchored to the true time (the shown time less the lead), so an admin whose clock is right is not refused while the node's clock runs ahead. (2) `clock sync` with a sender time of 4294967295, which would wrap to 0 and slew the whole clock, replies `ERR: clock cannot go before the build day`. (3) A GPS fix dated before the build day does not set the clock. (4) While a slew is running, an earlier time from the mesh time sync is refused (the clock keeps its slew; a trusted source can still retarget it). (5) What the uplink and the observer sign with never goes back while the clock slews; its slack over the clock shrinks as the clock catches up. (6) Known limit: a slew drags the clock at 11/12 speed, so a node held in a slew drifts that far from real time for as long as it lasts (ZephCore does the same), and the retained lead after a panic or halt is an estimate (unchanged while the slew would still have been running, else none). (7) A slewing set is not written to the retained clock, and the repeater, room server and sensor move their clock-anchored bookkeeping only for a forward step |
| Replay after a reboot | Marks restart at the boot clock less 10 s | Last-seen times persist: the login and CLI mark in `repeater/acl_ts` (unchanged, so an older EmberMesh still reads it), and the request mark, the blank re-login mark, each client's recent replies and the reply guard in `repeater/acl_mk` (format `EMM2`; the earlier `EMM1` is still read, and an image that knows only `EMM1` ignores the file). Without `acl_mk` the request mark starts at the login mark. The marks of read-only shared logins (RAM-only entries) and of evicted non-guest entries are in `repeater/acl_sh` (format `EMS1`, at most 40 keys, present only while there is one, written at the same 10-minute flush), so a recorded read-only login and the requests after it are refused after a reboot too; guest marks are not kept. On a room server the marks of an admin who is made a member are not kept either: remove the admin first (`setperm <key> 0`), then add them again with the new role. Do that from another admin, or set the right time on the local console first (`time <unix>`): there, without a trusted time, the removal forgets the marks (see `setperm <key> 0` below). Each of the three files is replaced atomically, so a power cut or a failed save leaves the old one. When a client moves between the files (removed, evicted, or back again), its marks are in the new file before they leave the old one. A reply that would change state if sent back (`password now: ...`, see below) is written at once, not at the 10-minute flush |
| Requests (REQ) and the replay mark | A request has its own mark; a login resets it (1.18.3) | The same, on the sensor too. Only a request the role answers moves the mark (as ZephCore). A request must be strictly newer than the last one (ZephCore 1.19.0: a repeated request is answered once), so a replayed keep-alive that sets `forceSince` cannot rewind the client's sync point |
| Blank (password-less) re-login | Answered above the login mark; resets the request mark (1.18.3) | Answered above the login mark and the client's last blank re-login (its own mark), so a recorded one cannot be replayed; never lowers the request mark (only a password login clears a forged one) |
| Failed-login limit (4 wrong passwords in 180 s) | No password is compared until the window ends (1.18.3) | The same, on the sensor too, except for a key that is already an admin in the access list (the request decrypted with its key), so a stranger cannot lock the admins out. A clock step moves the window with the clock. On a room server with `allow.read.only on`, ZephCore answers a wrong password as a guest login and does not count it. Here it counts too (a login without a password does not), and while the limit is spent nobody is refused, but no password is compared: everyone who signs in is a guest, except such an admin key. Members the room knows keep their rights. A member or admin it does not know yet gets guest rights until the window ends. The count is for the whole node, so four wrong passwords every 180 s, from anyone in range, keep it so for as long as they go on. The way out is to add the key: `setperm <key> 3` (admin) or `setperm <key> 2` (member), on the local console or from an admin the room knows |
| Our own CLI replies sent back as commands | The last 16 replies are refused, until a reboot (1.18.3) | The last 16 replies are refused, and so is each client's recent reply (up to 6 per client, matched by timestamp and content, so a real command at a reply's timestamp still runs), as a command or as a request; both survive a reboot. A reply is forgotten once the client's own clock passes it. When a 7th reply arrives, the oldest ordinary reply is pushed out and nothing else changes. Replies that would change state if sent back (`password now: ...`, replies that start with a space, which a `region load` would read as a region row, and every reply while a load runs) are kept longest: only when all 6 are such replies is the oldest pushed out, and the client's last timestamp raised to its timestamp, so a client whose clock is behind the node's waits until its clock passes it before the next command runs |
| Budget of failed datagrams per source hash (4 MAC failures in 5 min) | Every role; a good MAC refused for its content counts | Repeater, room server and sensor only (a companion or KISS modem must hear every peer, and a one-byte hash is easy to collide with or spend on purpose); a good MAC never counts. `get mac.throttled` (new) shows the datagrams not decrypted since boot |
| Failed BLE pairings | No limit | Connectable advertising pauses 30 s after the first failure, then 60 s after each further one, until a pairing succeeds |
| BLE pairing method | LESC, plus legacy for some hosts | LESC only |
| Time to type the BLE PIN | 15 s from connect | 15 s to start pairing, then 60 s from passkey entry (15 s after a failed pairing, until one succeeds) |
| Bonded link below authenticated level | Kept | Disconnected |
| `setperm` | Saved about 5 s later | Repeater and sensor: saved at once. Room server: saved about 5 s later, as ZephCore, and also before a reboot, a power-off or a restart into the bootloader, so the change is not lost |
| Removing a client whose clock was once far ahead (`setperm <key> 0`; repeater, room server, sensor) | The client is refused until that date, or until the node reboots | The marks survive a reboot (see above), so `setperm <key> 0` lowers them, also in `repeater/acl_sh`. Marks that lie ahead of the node's trusted time go down to that time; the others stay. From a remote admin they go no lower than the admin's own clock. On a node without a trusted time, the local console forgets the marks, and a remote `setperm` leaves them. The client can then log in again with the right time. The price: what someone recorded of that client that is dated after the time the marks went down to can be replayed. For an admin's recordings that ends at their date, on a node that knows the time; for other clients, and after a power cut, only when the client is let in again and sends something newer. What was recorded before that time stays refused. **Check the node's clock first, and set it with `time <unix>` if it is behind** (for example after days switched off): else today's recordings are among those that work again. After a removal on the console of a node without a trusted time, every recording of that client can be replayed, of any age. Recordings stay encrypted, and nobody can make new ones. A key that is no longer in the list still gets `Err - invalid params`: give it a role first (`setperm <full key> 3`), then `setperm <key> 0` |
| Room guest login when the access list is full | Evicts the least-active user. MeshCore 1.19 evicts an unsaved entry (a guest) first, else the least-active saved non-admin | Evicts guests only; refused if none; admins are never evicted |
| Read-only password (`set ro.password`, MeshCore 1.19) | Not in ZephCore 1.18.3. MeshCore 1.19: the repeater and the sensor give role read-only (1) | The same. The room server keeps the password and does not use it, as MeshCore |
| Sensor guest and read-only logins (MeshCore 1.19) | ZephCore 1.18.3: admin only. MeshCore 1.19: a guest password (blank = guests off) gives role guest with the base telemetry only (battery, MCU temperature); a shared read-only login gets no location (no `LPP_GPS` in telemetry or pushes, and a subscription that watches `LPP_GPS` is refused) | The same. A read-only role given with `setperm` is saved and not shared, so it sees the location, as MeshCore |
| Shared (guest and read-only) logins, MeshCore 1.19 | Not in ZephCore 1.18.3. MeshCore 1.19: kept in RAM only, never saved; a shared login never changes a saved entry's role and never evicts a saved entry (refused when the list holds no unsaved one); the admin password clears the flag; an admin login evicts unsaved entries first | The same, compared in constant time, and the replay check comes before the entry is added, so a refused login evicts nobody. Also, unlike MeshCore 1.19: a guest login evicts only another guest, never a read-only session (so anyone with the guest password, blank by default, cannot push the read-only sessions out); an entry that is evicted or removed leaves its replay marks in RAM (40 keys; a guest's marks only ever replace another guest's, so guest logins cannot push out a read-only user's marks), so a recorded login cannot re-create it; a new guest or read-only password (`set guest.password`, `set ro.password`) ends the shared sessions of that role at once (upstream keeps them, and a blank re-login keeps them alive); and at most 4 shared logins hold a telemetry subscription at once (repeater and sensor) |
| Received texts that are not UTF-8 text then zero padding | ZephCore 1.18.3 takes any byte 0x20 to 0xFE before the NUL. MeshCore 1.19 drops a text that is not valid UTF-8 (by lead and continuation bytes; no C0 control but TAB, LF and CR) followed by zeros, allowing one attempt byte after the NUL; the repeater, room server and sensor then set `ERR_EVENT_DIAG1` (`0x0100` in the status `err_events` and the `errors` of `stats-core`) for a known client's text | The 1.19 rule, on the companion and the three servers, with `ERR_EVENT_DIAG1` on the servers. Also accepted, so ZephCore 1.18.3 senders are not dropped: a plain text whose byte after the NUL (zero or the attempt number) is followed by ZephCore's padding hint `0x5A`, then zeros. Stock 1.19 drops it |
| Blank re-login and activity | MeshCore 1.19 marks the client active (ZephCore 1.18.3 does not) | Marks it active, as MeshCore 1.19, on the repeater, room server and sensor |

## Bluetooth services

The companion's GATT attribute table is ZephCore's, handle for handle: GATT with Service Changed
(1 to 4), GAP with Device Name, Appearance and Peripheral Preferred Connection Parameters (5 to
11), Device Information (12 to 20), the Nordic UART Service (21 to 26) and, on nRF52840, the
buttonless DFU service (27 to 34). Properties, permissions and UUIDs are ZephCore's too, so a
phone's cached handles stay valid when the node moves between ZephCore and EmberMesh. What
differs:

| Item | ZephCore | EmberMesh |
|---|---|---|
| Device Information, Manufacturer Name | `ZephCore` | `EmberMesh` |
| Device Information, Software Revision | `Zephyr` | `Embassy` |
| Device Information, Firmware Revision | ZephCore's version, e.g. `1.18.3-zephcore` | EmberMesh's version, e.g. `EmberMesh v1.19.0.1`, or `EmberMesh v1.19.0.1-rc.8` for a pre-release. The app's device query shows the same text, in both, but for a pre-release of EmberMesh: see [CLI](#cli) |
| Device Information, Model Number | A separate model string per board | The board name `ver` reports. The same on the T1, T-Echo, XIAO nRF54L15 and XIAO ESP32-S3; ZephCore says `Seeed XIAO nRF52840` (EmberMesh `XIAO nRF52840`) and `RAK3401 1W` (EmberMesh `RAK 3401`) |
| A phone writes the GAP Device Name (encrypted link) | Becomes the Bluetooth name until the next name change | Answered as accepted, not applied: the name follows the node name |
| Supervision timeout, T-Deck only | Preferred Connection Parameters say 420 ms | They say 5 s (the other three values, and every other board, are as ZephCore), and an authenticated link below 2 s is asked once for the relaxed parameters (15 to 45 ms, latency 4, 5 s): some computers use the reported value for the whole link and lose it on a weak signal |
| When Service Changed is sent | Bonded, subscribed phone, when ZephCore's layout version number is newer than the one the phone saw | Bonded, subscribed phone, when the table's database hash differs from the one the phone saw |

Both send Service Changed for the whole table, 1 s after the bonded link is encrypted, only to a
phone that subscribed to it, and store per bond what the phone has seen. EmberMesh keeps that, and
the phone's Service Changed subscription, in its own bond store (formerly reserved bytes of each
bond record, so an older EmberMesh image still reads the store). EmberMesh waits 5 s for the
phone to confirm and disconnects if it does not; after three such timeouts in one boot it treats
the phone as up to date (ZephCore retries on every reconnect). It saves one phone's Service
Changed state at most four times per boot; further changes last until the link ends. A phone bonded to an EmberMesh
image from before this table holds the old handles and never subscribed: refresh its services
once (see [ota.md](ota.md)).

## BLE connection pacing

ZephCore asks the phone, after the first sync, for a 15 to 45 ms connection interval with
latency 4. The node may then skip 4 connection events, so one app request can wait up to
225 ms. EmberMesh keeps those values at rest and adds a faster mode for bursts:

- When the app writes twice within 1 s, the companion asks the phone for 15 to 30 ms with
  latency 0.
- After 15 s with no writes, it asks for ZephCore's 15 to 45 ms with latency 4 again.
- Requests are at least 2 s apart. The phone decides: if a fast request fails, the
  companion asks again on a later burst, and after 3 failures it stops asking on that link. A
  request that could not start because another link procedure was running is retried 2 s
  later and is not counted. Dropping the link resets the state.

This changes BLE timing only, has no setting, and does not touch the radio or the companion
protocol. It applies to the nRF52840, nRF54L15 and ESP32-S3 companions.

## Storage and files

- **Never formats a volume that has data**. ZephCore formats after any failed mount.
  EmberMesh formats only a completely blank region, or on `erase`. If it cannot read the old
  volume, it runs with a temporary identity and discards saves until you `erase`.
- **Unmountable storage is announced at boot.** When the internal volume holds data littlefs
  cannot mount (another firmware's, for example Meshtastic's app code where `/lfs` starts, or damaged data), the
  companion, repeater, room server and sensor print one console line at boot: `WARNING: storage
  cannot be mounted: settings, contacts and identity will not be saved; if this board ran other
  firmware, flash its wipe image once (this erases the storage)`. ZephCore says nothing (it formats). It is
  a console line only: no CLI reply and no file changes. The fix is the board's wipe image, once
  ([flashing.md](flashing.md#coming-from-another-firmware)).
- **Bonds are erased by a factory reset**, and a retry marker (`/lfs/bonderase`) makes sure an
  interrupted erase finishes at the next boot.
- **Failed saves are retried** (60 s, or 10 min on a full volume). ZephCore loses them at reboot.
- **A full volume refuses new contacts** with `ERR_CODE_TABLE_FULL` and sends `PUSH_CODE_CONTACTS_FULL`
  to the app, instead of losing them silently.
- **Contacts are chunk files, as in ZephCore 1.19.1.** Both write `/contacts3.000`,
  `/contacts3.001`, ...: one filesystem block of whole 152-byte records each (26 on every volume
  here, 4 KiB blocks), in table order, transient contacts left out. A save replaces only the
  chunks whose bytes changed, each atomically (`.tmp`, then rename), so it needs one free block
  where a single file needs a second copy of the list; a single `/contacts3` cannot be saved past
  about 323 contacts on the 128 KB internal volume of the Heltec T1, T096 and RAK3401. This
  applies to every companion (nRF52840, nRF54L15, ESP32-S3), on `/lfs` and `/ext`, and the files
  are byte for byte the ones ZephCore writes (checked against ZephCore's own chunk code, see
  `em-app/tests/zephcore_chunks.rs`). A node moves between ZephCore 1.19.1 and EmberMesh with
  its whole contact list in both directions.
  - **Upgrade.** A single `/contacts3` (ZephCore 1.18 and 1.19.0, upstream MeshCore, an older
    EmberMesh) is converted at the first boot exactly as ZephCore does it: from its tail, one
    chunk at a time, truncating the file after each, with the empty marker `/contacts3.mig`
    while it lasts. A power cut at any step resumes at the next boot. Chunks found beside a
    `/contacts3` without the marker are older (written before a downgrade) and are discarded.
  - **EmberMesh's earlier split layout** (development builds only: `/contacts3` with 107
    contacts and `/contacts3.1` to `/contacts3.48` with 26 each, a different marker) is read as
    one list and converted the same way. Its marker is 11 bytes and ZephCore's is empty, so
    they cannot be confused; the conversion marks itself with the 4 bytes `EMC1` (a third length,
    so no marker is mistaken for another). Overflow files left without `/contacts3` are older
    than the chunks and are removed at boot. Only the nRF images (which ever wrote that
    layout) carry this conversion; the ESP32-S3 and T-Deck images leave it out.
  - **The conversion writes its chunks in place.** ZephCore replaces each chunk atomically
    (`.tmp`, rename). While `/contacts3` still holds the records, this firmware writes the
    chunk straight into its final name in steps of four records, because nothing reads that
    chunk until the file has been cut back past it (a cut leaves a short chunk that the next
    boot writes again). Each step is a littlefs commit, so a chunk costs up to about seven
    block rewrites instead of one, once per node, at the first boot (about 100 block erases
    for 350 contacts). Later saves are atomic replaces, as in ZephCore. Loading and migrating
    every state a power cut can leave gives the same list and the same files as ZephCore's own
    code (`em-app/tests/zephcore_chunks.rs`, `cut_states.txt`).
  - **A split-layout conversion continued by ZephCore.** If a power cut stops the conversion of
    the earlier split layout (nRF development builds with more than 107 contacts) and the node
    then runs ZephCore 1.19.1, ZephCore ignores the overflow files: the records between the end
    of the head and the first chunk copied so far are not in what it loads, and it removes the
    marker when it finishes. A single `/contacts3` conversion has no such window.
  - **Stale overflow files** `/contacts3.1` to `/contacts3.48` beside a single `/contacts3`
    written afterwards (an older development build, or a restored backup) are read as the
    split layout, so their contacts are appended to the list. Only builds that convert the
    split layout (the nRF images) do this.
  - **Internal and external volume.** Where `/ext` is usable, a finished chunk list on `/lfs`
    moves to `/ext` (highest chunk first, so chunk 0 appears last). A conversion that is under
    way on `/lfs`, or a move that failed, keeps the contacts on `/lfs` for that run, and
    the move is tried again at the next boot; `/lfs` files are never deleted while they may be
    the only copy.
  - **A key found in two chunks** (a save cut by a power loss) is loaded once, from the earlier
    chunk, and a save soon after boot writes it once, as ZephCore's load does without the save.
  - **More contacts than the table holds.** The load stops at the first contact the table
    cannot take, and the next save drops the rest, as ZephCore does. (The earlier split layout
    kept them on flash; the boot prints a notice.)
  - **A full volume** refuses a new contact (`ERR_CODE_TABLE_FULL`) while a save would not fit:
    one free block to replace a chunk and one spare, besides any chunk it adds. ZephCore has no
    such check.
  - **Going back.** ZephCore 1.19.1 reads the chunks. ZephCore 1.19.0 and older, and EmberMesh
    releases before this layout, read only `/contacts3`: they start with an empty contact
    list, the chunks stay on flash, and when you upgrade again the contacts they saved
    meanwhile replace the chunks (chunks beside a `/contacts3` are older).
- **Saved adverts are written to flash in batches** (companion, `adv_blobs`). ZephCore writes
  each advert at once. EmberMesh keeps newly heard adverts in RAM and writes them together within
  15 minutes of the first new advert (sooner when 16 changed records are held), and at once before
  a reboot, a power-off (user or low battery) or a switch to firmware-update mode (`start dfu`,
  `start ota`, BLE DFU, the ESP32-S3 WiFi OTA reboot). Share and export contact see them at once. The file keeps
  ZephCore's format. A power cut, a crash or the USB 1200-baud bootloader touch can lose up to 15
  minutes of newly heard adverts (the next advert of each contact stores it again). The reason
  is flash wear: with more contacts than slots, every advert was a block erase on the internal
  flash of a board without external flash.
- **The repeater's dead-pair table** is `/lfs/repeater/filter`, ZephCore 1.19.2's file and format
  (see [Repeater request filter](#repeater-request-filter-zephcore-1192)). A file in any other format
  is replaced by an empty table at boot, once, as ZephCore does.
- **KISS has its own identity** (`/kiss/_main.id`) instead of sharing the server one.
- **Old prefs files** (`new_prefs`, `repeater/prefs`) are read only if `prefs.json` is unusable.
- **`ro_pass` (the read-only password, MeshCore 1.19) is written to `prefs.json` only when it is
  set**, right after `guest`. MeshCore 1.19 always writes it (`ro_pass:""` when empty); a node
  without one keeps the bytes of ZephCore 1.18.3, which ignored the key. ZephCore 1.19.0 writes it
  as MeshCore does, so `p3_prefs` and `p3_cli` drop an empty `ro_pass:""` from the oracle text
  before comparing (nothing else is normalized). An absent key reads as no read-only password.

## CLI

Replies match ZephCore's, with these exceptions. Details are in [cli.md](cli.md).

- `ver` prints `EmberMesh v<MeshCore base>.<revision> (Build: <date>)`. A pre-release adds its
  number to the version, `EmberMesh v1.19.0.1-rc.8`, here and wherever the node reports it. In the
  answer to the app's device query the version has 20 bytes, so a pre-release leaves out the name
  there: `v1.19.0.1-rc.8`. The version is also in a repeater's or room server's answer to a request
  for its owner info, which has a size limit: the version, node name and owner info together
  (not counting the two line breaks between them) can have at most 161 bytes when the request
  came over a known path, and 155 when it came as a flood, less the bytes of the path it took. A longer answer is cut there, not inside a character, as
  ZephCore 1.19.2 does. A pre-release first leaves out the name in front of its version, so less
  of the owner info is cut.
- Flood auto-resend and repeater spam rules are new: `get/set flood.retry`, `flood.retry.wait`,
  `flood.advert.gap` and `flood.rate`, `get flood.retry.stats` and `get flood.drop.stats`. They are
  EmberMesh additions, not in ZephCore. FluxCore has `flood.retry` with the same command names;
  EmberMesh's stats reply formats are its own. Keys that used to answer `??: <key>` (`get`) or
  `unknown config: ...` (`set`) now have replies. Usage: [cli.md](cli.md#flood-resend-and-spam-rules).
  - **Companion default.** `flood.retry` is 1 on a companion (0 on the other roles). A companion
    may therefore transmit one more time than ZephCore does, when it hears no repeat of a packet.
    `set flood.retry off` restores ZephCore's behaviour. A resend is byte-identical, so receivers
    drop it as a duplicate.
  - **`prefs.json`.** The keys `f_retry`, `f_retry_w`, `f_adv_gap` and `f_rate` are stored inside
    `zc{}`. Each is written only when it differs from the role's default, so a node on the
    defaults keeps ZephCore's bytes. (`f_retry` is written as `0` on a companion set to off.)
    ZephCore ignores them. `f_adv_gap` and `f_rate` exist on repeater, room server and sensor
    only.
  - **Repeater only.** `flood.advert.gap` and `flood.rate` act only on a repeater. On a
    companion, room server or sensor both `get` and `set` reply `Error: not supported on <role>`.
- Find me is new on the companion: `find me`, `find beep`, `find stop`, `get find`,
  `get find.allow`, `get find.last`, `set find.allow` and `set find.deny`. Usage:
  [cli.md](cli.md#find-me).
  - **Not in ZephCore.** These are EmberMesh additions. FluxCore has similar commands, but
    EmberMesh does not claim to talk to FluxCore's: the request is a plain CLI-command message
    with the text `find me`, and the reply text is EmberMesh's own.
  - **`/find_acl`.** The allow list is stored in its own file, `/find_acl` (magic `EMF1`, up to 8
    key prefixes). ZephCore ignores it. After a move back to ZephCore the list is kept, and
    ignored.
  - **The alert overrides mute and LED-off.** The T1 buzzer sounds with the buzzer muted. The LED
    strobes with `set leds off`. ZephCore has no such alert.
  - **A flagged contact's `find ...` lines now run.** On a companion, a contact with the
    remote-CLI permission used to get `Unknown command` for `find ...` lines. It now runs them.
    A contact on the allow list, without the permission, can run only `find me` and
    `find me stop`.
  - **Owner stop and replay window.** For 5 minutes after the alert is stopped on the device,
    a `find me` from an allow-listed contact is answered but does not sound. With its clock set,
    the lost node drops a remote `find me` stamped more than 5 minutes from its clock. Neither
    applies to other remote commands.
  - **Remote CLI.** Other remote commands are unchanged.
- Damaged-packet recovery is new on the companion: `dmg on|off|reset`, `set dmg.all`,
  `get dmg`, `get dmg.from` and `get dmg.log`. Usage: [cli.md](cli.md#damaged-packets).
  - **Not in ZephCore.** These are EmberMesh additions. FluxCore has a similar `dmg` feature;
    EmberMesh's replies and behaviour are its own, and not compatible with FluxCore's.
  - **Off by default, and it changes nothing else.** A damaged frame never reaches the mesh: no
    ack, no forwarding, no path learning, no contact change.
  - **`prefs.json`.** The key `zc.dmg` is written whenever its value is not 0: while recovery
    is on, or while `dmg.all` is set (even with recovery off). With both off it is left out, so
    such a node keeps ZephCore's bytes. ZephCore ignores it. Other roles do not read it.
  - **Radio.** While `dmg` is on, the radio keeps frames that failed their payload CRC (with a
    valid header) in a slot of their own, for the companion only. `recv_errors` counts them as
    before. With `dmg` off, the radio behaves as it did.
  - **LR2021.** The radio driver now clears its RX FIFO on every receive error, whether `dmg` is
    on or not. With `dmg` off the receive path is otherwise unchanged (same checks, order, SPI
    reads and errors); the added clears are after a bad frame length and after a failed SPI
    transfer or busy wait while reading a frame, where it did not clear before.
- `get mac.throttled` is new (repeater, room server, sensor): datagrams not decrypted because
  their source hash spent its failure budget, since boot.
- `get radio.active` is new. It also shows the RX duty-cycle state (`dc:on`, `dc:off`,
  `dc:fallback` or `dc:forced-off`) and, once the radio chip had to be restarted, how often and why
  (`restarts=<n> (<reason>)`).
- `advert`, `advert.zerohop` and `discover.neighbors` refuse while transmit is off.
- `set tx` refuses a value above the board's ceiling (22 dBm on most boards, 19 on the B&Q Station G2, 17 on the AB Labs LR2021 carrier).
- `erase` and `region save` always reply `OK`, even if the write fails.
- `rxduty` is honoured only by the companion and the sensor.
- `io` on the sensor writes through the board's GPIO word, but no board here has one: it reads 0
  and ignores writes, as MeshCore's base board does.
- Packet logging (`log start`, `log stop`, `log erase`, `log`) works on the repeater and the room
  server, in MeshCore's line format (time, length, type, route, payload length, SNR, RSSI, score,
  and for path, request, response and text packets the two one-byte hashes). ZephCore writes no
  file, and MeshCore's file grows without a limit. EmberMesh keeps two segments of 8 KiB
  (`/packet_log`, `/packet_log.1`), so at most about 16 KiB, and drops the oldest segment when
  both are full. Lines are written in batches (768 bytes, or 60 s after the first, and never
  within 30 s of the last write, so traffic in range cannot wear the flash faster; lines that
  arrive while the buffer is full are dropped), on `log stop` and before a reboot or power-off,
  so a power cut can lose the last minute. Logging is off after
  every boot. `log` works from the local console only. No frame bytes, keys or text are logged.
  While `log` streams the file the node does not route packets, as in MeshCore. The stream ends
  after 60 s, or after 3 s with no room on the console, and then drops the rest and the `EOF`. The log never
  takes the last 8 free blocks of the volume (32 KiB): when less is free, lines are dropped
  instead of written, so prefs and the ACL can always be saved. After a reboot the newer segment
  is found from a closing empty line the old one gets when it is left, not from the clock.
  The companion and sensor roles keep the old replies and write nothing.
- `gps` has MeshCore 1.19's commands and replies (`> on, active, 7 sats 3m ago, periodic (300s)`,
  `gps fix`, `gps once [-s]`, `gps period`, `gps firstfix`, `gps fix_stats`, `OK` / `Error, ...`),
  with these approximations of the receiver driver:
  - `gps once` switches a receiver that is off on for one acquisition window and off again after
    its fix or the end of the window; on a periodic receiver in standby it wakes it. There is no
    hardware enable switch, so `Error, gps hw switch off` never appears. `-s` and `gps sync`
    set no flag to take the next fix's time: every validated fix sets the clock here already.
    `gps sync` replies `OK` with the GPS off and does nothing then.
  - `gps firstfix` is the cold-start window (300 s by default, 0 = no limit). A repeater, room
    server or sensor keeps its fixed five-minute time-sync window whatever it says.
  - `gps fix_stats` counts a window as a miss when it ends without a validated fix. Times to
    first fix are measured from the start of the window and count only the first fix of a window,
    so an always-on receiver reports one per boot or switch-on.
  - `gps period` is its own pref (`gps.period`), kept with the duty interval `gps.int` that
    `set gps duty` sets and the receiver runs on (10 s to a week; a period outside that is kept as
    given and run clamped). The file carries `gps.period` only when it is not `gps.int`, so a
    file that never set a different period is ZephCore's byte for byte; a file with
    `gps.period` (MeshCore 1.19's) runs on it. Stock 1.19 reads a file without it as continuous.
  - The GPS guard (`gps guard`, `gps fence`, `gps ref`) is ZephCore 1.18.3's, on by default: see
    [GPS guard](#gps-guard-zephcore-1183).
  - On a board without a GPS, `gps period` answers its stored value (`> 300`), where `gps`,
    `gps fix` and `gps period <s>` say `Error, gps provider not found`. Stock 1.19 reports the
    missing provider for all of them.
- The companion sends its own position to the app only in the `SELF_INFO` reply to `APP_START`,
  when the app connects, as MeshCore and ZephCore do; there is no frame that pushes a changed
  position. A GPS fix updates the position in RAM, so an app that connected before the first fix
  (which can take minutes after boot) keeps showing the old saved position until it reconnects or
  is restarted. The node's screen and the telemetry are live and show the fix at once. Not a
  difference from upstream; noted here because it looks like a fault.
- An unknown `get <key>` or `set <key> ...` on the companion's local console answers `??: <key>`
  or `unknown config: <key> ...`, as ZephCore does. Stock MeshCore 1.19 answers `Unknown command`.
  A remote contact still gets `Unknown command` for anything outside upstream's companion set.
- The companion's `set tz.offset <f>` takes any number from -12 to 14 and replies `OK`, as
  MeshCore 1.19 does (ZephCore refuses what is not a whole quarter hour). The value is kept as
  given for `get tz.offset` (`> 5.3`, `> 5.75`), also after a reboot (the prefs file is read
  back as written, as MeshCore 1.19; ZephCore rounds it to a quarter hour when it loads), and the
  clock uses the nearest quarter hour. A value outside -12 to 14 (or not a number) in the file
  loads as 0.
  Text that is not a number sets 0, as upstream's `atof` does. `default` is still accepted.
- The companion's `get/set buzzer` has MeshCore 1.19's replies (`> on`, `> off`, `OK`,
  `Error: state must be on or off`). The ZephCore modes stay: `set buzzer 0|1|2|3|vibrate|sound|
  default` and the mode in `get buzzer mode`. `get buzzer` says `on` when the buzzer sounds
  (sound, or sound and vibration). A remote contact (the companion's remote CLI) reaches only
  `set buzzer on|off`; its other forms answer `Error: state must be on or off`, as upstream.
- The companion's `get/set adc.multiplier` has MeshCore 1.19's replies and range (`> 2.500`,
  `OK - multiplier set to 2.500`, `Error, must be from 0 to 10`, `Error: unsupported`), not
  ZephCore's 100-30000 and trailing text. `set adc.multiplier target|full` stay, on the local
  console only: a remote contact gets `Unknown command` for them. The pref is
  written as `zc.adc_mult` as before and also read from `comp.adc_mult`. No board here applies
  a multiplier, so the answer today is `Error: unsupported`. The repeater, room server and
  sensor answer `Error: unsupported by this board`, to `target` and `full` too (`Error: no ADC
  reading on this board` or the target range error come first where they apply).
- `get/set ble.name` on the companion is MeshCore 1.19's: the Bluetooth name is advertised as
  set, with no `MeshCore-` prefix; without it, `MeshCore-` and the node name. Names are cut to
  28 characters, as the default name is, and `:` and `;` become `-`. A change applies at the next
  advertising restart, not only after a reboot.
- `tempradio` takes 1 to 35000 minutes and, as `set radio`, the app and the prefs loader, only a
  LoRa bandwidth of the radio (ZephCore 1.18.3); a typed `7.8`, `10.4`, `15.6`, `20.8`, `31.25`,
  `41.7` or `62.5` runs as the chip's bandwidth, as in ZephCore. An LR1110 (Seeed T1000-E, Elecrow
  ThinkNode M3) has no 7.8 kHz: see [7.8 kHz on an LR1110](#78-khz-on-an-lr1110).

## 7.8 kHz on an LR1110

The LR1110 (Seeed T1000-E, Elecrow ThinkNode M3) has LoRa bandwidths from 10.4 to 500 kHz, with no
7.8 kHz. EmberMesh refuses it, so the radio never stays on another preset than the one asked for:

- `set radio` and `tempradio` reply with their usual error, which says `bw 10-500` on these boards
  (`7-500` elsewhere).
- The app's radio setting gets the illegal-argument error, and the KISS modem refuses `SET_RADIO`.
- A saved preset with 7.8 kHz (for example from a node that ran other firmware) is an
  [invalid saved radio setting](#invalid-saved-radio-settings). From an older binary companion file
  the node's other settings are still read.

## Refused calibration on an LR2021

An LR2021 refuses the front-end calibration of a frequency, or reports it saturated, when a strong
signal is on the air during it. ZephCore repeats a saturated one up to 10 times and a refused one not
at all, then carries on with an uncalibrated receiver. EmberMesh repeats both until one passes (see
[Transmit guard](#transmit-guard) for the timing), at boot, at a change of the settings, in a receive
recovery and after a recalibration for temperature, and does not use the radio before that.

## Radio frequency ranges

ZephCore accepts 150-2500 MHz on every board. EmberMesh accepts only what the board's radio can
tune to: 150-960 MHz on an SX126x or LR1110, and also 1900-2500 MHz on an LR2021. Without that, the
radio would stay on another preset than the one asked for.

- Every setter and the prefs loader check this: `set radio`, `set freq`, `tempradio`, the app's
  radio setting, the KISS `SET_RADIO` and the observer's `set freq` (300-960 MHz here).
- The error replies are unchanged, except for a frequency within 150-2500 MHz that the radio
  lacks: they then name the true range (`150-960`, or `150-960 or 1900-2500` on an LR2021).
- On 2.4 GHz an LR2021 sends with at most 12 dBm. A higher TX power setting is kept and applies
  again below 1 GHz.
- If the radio driver still refuses a preset, transmit stops until one is applied. The node keeps
  receiving on the last preset that ran (if none ran since boot, it receives nothing), and
  `get radio.active` shows that one with `tx_enabled=0 (settings not applied)`.
- A remembered off-grid home frequency that the radio lacks is forgotten.

## Invalid saved radio settings

A saved preset is invalid when its frequency is outside the [radio's range](#radio-frequency-ranges)
or is not a finite number, its spreading factor is outside 5-12, or its bandwidth is not a LoRa
bandwidth of the board's radio.
ZephCore replaces such a preset with the default one and transmits on it (and lets a NaN frequency
pass). EmberMesh replaces it too, a NaN frequency included, but **transmit stays off**, as on a
fresh node, until you set a preset (`set radio`, `set freq`, or the app). This applies on every
board and role, to `prefs.json` and to older binary prefs files. The node receives on the default
preset meanwhile, and stays off across reboots and other settings changes. Its TX power goes back to
the default too. Its other settings are kept, except from an older binary companion file: that one is
rejected as a whole (it is then another format, or corrupt), as in ZephCore, apart from the 7.8 kHz
case above and a frequency within 150-2500 MHz that only this radio lacks.

A companion in off-grid mode keeps its off-grid frequency (to receive on), its repeat setting and
its home frequency.
The record that no preset is set is written before any settings file: if the flash refuses it,
settings are not saved until it succeeds, unless you set a preset.

The coding rate is not part of this: as in ZephCore, one outside 5-8 is clamped to the nearest end
on load, and the node transmits.

`set radio` and `tempradio` also refuse a spreading factor or coding rate too large for a byte
(`264`), which ZephCore reads as the value modulo 256.

## Over-the-air updates

Steps and limits: [ota.md](ota.md). What differs from ZephCore:

- **The bootloader version token stops at any non-printable byte.** `get bootloader.ver` and the
  `gdfu-` check on nRF52 read the version from the bootloader's flash text. ZephCore ends the token
  only at NUL, space, CR or LF; EmberMesh also ends it at a byte outside `0x21`-`0x7E`. A real
  version string is plain ASCII, so the replies are the same.
- **ESP32-S3 companion: WiFi, not BLE.** ZephCore updates its ESP32-S3 companion over BLE (SMP,
  MCUmgr). EmberMesh reboots into an OTA mode, with BLE off, and opens a hotspot
  (`EmberMesh-OTA`, `192.168.100.1`, upload page at `/update`). The repeater and room server use the
  same mode.
- **The uplink images update over their WiFi station only.** `repeater_uplink` and
  `room_server_uplink` have no hotspot: `start ota` opens the upload page on the node's address on
  the uplink's network, with no reboot (as on the observer). With the uplink off it replies
  `Error starting OTA: WiFi is off - set uplink.wifi.ssid, uplink.wifi.psk, uplink.enable on, then
  reboot`, and without an address `Error starting OTA: WiFi not connected - check
  uplink.wifi.ssid, uplink.wifi.psk and get uplink.status`; `ota.ap` does not exist there. USB
  flashing remains the fallback.
- **OTA mode is entered by a reboot and ends by itself.** It closes after 600 seconds without
  upload progress and in any case 1200 seconds after it opened, then the node reboots to normal
  operation. `start ota` does not reboot when no update can be taken (no OTA partition table, the
  running image not confirmed yet, an update already installed, OTA refused): it replies
  `Error starting OTA: -5` or `-1`.
- **Updates are signed.** The node refuses a package that is not signed by the release key, or
  is for another board or role. A new image that crashes twice before it has run healthy for 60
  seconds is reverted. Downgrades to an older signed release are allowed.
- **Dev builds accept unsigned packages.** A build made without a key says so in the `start ota`
  reply. Never run one in the field.
- **New pref `ota.ap`** (ESP32-S3 repeater and room server with the hotspot): `open` (default) or `password`. It is
  stored as `zc.ota_ap` in `prefs.json`, and written only when it is `password`, so a node on the
  default keeps ZephCore's bytes.
- **`start ota` reply suffixes.** ZephCore replies `Started: http://<address>/update`. EmberMesh
  adds ` (WPA2 key <key>)` when `ota.ap` is `password`, and ` (WARNING: dev build, unsigned updates
  accepted)` on a dev build with an open hotspot.
- **Buttonless DFU on the nRF52840 companion** is ZephCore's service (`0x1530`, handles 27 to 34),
  and needs a bonded, authenticated link, as ZephCore's.

## Roles

| Role | Difference |
|---|---|
| Repeater | Telemetry subscriptions (`REQ_TYPE_SUBSCRIBE` 0x08, `REQ_TYPE_UNSUBSCRIBE` 0x09, MeshCore 1.19) as upstream: read-only role and above, timeout capped at 1 h, pushes on change, direct or flooded in the subscription's scope. Unlike upstream, a shared read-only subscriber gets pushes without `LPP_GPS` records and may not watch `LPP_GPS` (the sensor's rule; upstream's repeater sends it the position). The sensors are read only while a subscription is active (upstream reads every minute, which on a GPS board asks for a fix); the first push comes at most one interval (60 s) after the subscription, as upstream's. An `LPP_GPS` delta watches movement (a distance in metres), as on the MeshCore 1.19 sensor; upstream's repeater compares it as a plain number. A delta list shorter than its stated length is padded with zeros, and the `LPP_GPS` test reads the padded list. At most 4 shared logins hold a subscription at once (upstream: no limit but the access list), since every push to a client without a path is a flood. A telemetry request (`REQ_TYPE_GET_TELEMETRY_DATA`) reads the board's sensors with the requester's mask, as upstream (a guest gets the base telemetry); unlike upstream's repeater, a shared read-only login gets no location there either. No voltage field if the board has no battery reading. |
| Repeater built with an extension | Not in ZephCore or MeshCore, and not in any released image: those answer `ext` as an unknown command. A firmware project of your own can link an extension into the repeater ([extensions.md](extensions.md)). It can send and receive on its own channels, refuse forwards and override some flood and advert settings; `prefs.json` keeps the owner's. Such an image has the commands `ext`, `ext on` and `ext off`, for the console and remote admins: off stops the extension at once and over restarts, on takes effect at the next restart. After four failed starts in a row it runs without the extension until the next restart, and it stops in the fault console after five, not after two. |
| KISS modem | Own identity. `KEY_EXCHANGE` with an invalid peer key answers `INVALID_PARAM`. `SET_TX_POWER` also applies to the radio at once. `ENCRYPT_DATA` takes up to 184 bytes of plaintext, as ZephCore 1.18.3 (upstream MeshCore takes more). Protocol version 2 in MeshCore 1.19's form: `GetCapabilities`, the AGC reset interval (4 s steps, 0 to 1020 s, 32 s at power-on; a reset waits for a transmission and for host output, and the radio skips it while a frame arrives and on a chip that needs none), the FEM state (RX gain only, on the boards whose FEM receive path is switchable: the Heltec T096, V4.3 and V4-R8; elsewhere the capability bits are clear, `GetFemState` is `0 0` and a change answers `Unsupported`; a change over KISS is not saved, and the state read back is the one asked for, which the radio applies a moment later) and the boosted RX gain. ZephCore 1.18.3 answers the AGC commands with `Unsupported`. `SetRxBoostedGain` answers `TxBusy` while host output waits, as upstream, but this modem reads no host input while its output queue is full, so the request usually waits instead. The boosted-gain state reported is the last one set, not read back from the chip. |
| Sensor | Never forwards, and refuses `set repeat on` (`ERR - repeat now deprecated`), as ZephCore; MeshCore's sensor takes it and forwards. Compares passwords in constant time and, as the EmberMesh repeater and room server, compares none while the failed-login limit is spent, keeps separate request and blank re-login marks, refuses its own CLI replies sent back as commands or requests and drops texts that are not valid UTF-8 text then zero padding (see [Security and access](#security-and-access)). Refuses an empty admin password. No voltage field if the board has no battery reading. Boot advert about 10.5 s after boot. A telemetry subscription is capped at 1 h, as on the MeshCore 1.19 repeater (upstream's sensor grants any `u16` timeout, about 18 h), and at most 4 shared logins hold one at once. A new subscribe keeps the snapshot of the last push, as upstream. |
| Observer | Listen only; never transmits. See [Observer](#observer) |
| Room server | The login reply sends `FIRMWARE_VER_LEVEL` 2, as ZephCore (stock MeshCore 1.19 sends 1). Request dropped before the replay window advances when the job queue is busy, so a client retry works. A request at the same timestamp as the last one is not answered again, as ZephCore 1.19.0. Can have the MQTT uplink (ZephCore's room server has none). See [Repeater and room server uplink](#repeater-and-room-server-uplink) |

## Repeater request filter (ZephCore 1.19.2)

Automated pollers and login loops whose target never answers flood the mesh with requests. The
repeater (the bridge and uplink repeater images too) learns when a requester's requests to a target
go unanswered, and then relays one of them per hour; it holds back a requester that many targets
leave unanswered (a sweeper) the same way. This is ZephCore 1.19.2's filter, ported rule for rule: the commands and their reply texts are in the [CLI reference](cli.md#request-filter).
Stock MeshCore has nothing like it. Room servers and sensors do not forward, so they have no filter
(`filter` there is an unknown command, as in ZephCore).

- **The rules.** A flood `REQ` is tracked by (source byte, destination byte) and a flood `ANON_REQ`
  by (first 4 bytes of the sender key, destination byte). After 8 requests with no reply, spread
  over at least 2 hours, the pair is dead: one request per hour is relayed (the probe) and the rest
  are refused. A pair that has been answered is dead only after 7 days without a reply. Any
  `RESPONSE`, `PATH` or `TXT_MSG` from the target to the requester, flood or direct, makes the pair
  live again. A requester with 16 requests to at least 8 targets (told apart by 5 bits of the
  hash, as in ZephCore) over at least 2 hours and no reply is a sweeper and gets one request per
  hour relayed, except to targets that have answered it; 16
  requesters are followed, in RAM only. Only flood requests can be refused; requests addressed to this
  repeater are not tracked at all. 128 pairs; a full table drops one-off pairs before busy or dead
  ones; a pair not heard for 7 days is forgotten. `filter off` only stops refusing; the table keeps
  growing. The check runs last, after the hop limit, the region map, `loop.detect`, `flood.advert.gap`
  and `flood.rate`, and after the [request rate limit](#repeater-request-rate-limit-embermesh), so
  a packet an earlier rule refused is not counted. (A request the filter then refuses has already
  been counted by `flood.rate`, which is EmberMesh's own rule and off by default, and has had its
  rate-limit token given back.)
- **The clock is minutes of uptime**, as ZephCore's (a 16-bit count, 45 days to a wrap, which the
  rules allow for); a change of the wall clock does not touch it. The table is saved as ages, so
  time the node was off does not count.
- **A restart does not make an old pair young.** A pair that is asked only every few days can go
  without a reply for more than 45 days before its 8th request. The saved age has then wrapped.
  ZephCore saves the wrapped age, so after a restart it can take up to 7 more days (2 hours for a
  pair that was never answered) until the pair is dead. EmberMesh saves the time the pair needs
  (2 hours or 7 days) in place of such an age, so its next request after a restart finds it dead.
  The file format is the same, and ZephCore reads it.
- **Saved to `/lfs/repeater/filter`** (version 3, at most 1,924 bytes, written whole and atomically)
  within a minute after a pair dies or revives, at the first hourly tick 6 hours after the last
  save for other changes, and at once for `filter clear`: about 4 routine writes a day, as ZephCore.
  As in ZephCore, a version 2 table (ZephCore 1.19.1, or an earlier EmberMesh) is not read: it is
  rewritten empty at boot, and the pairs are learned again. The same happens to the version 3 table
  on a node moved back to such a version.
- **`filter on|off` is the `zc.fwd_filter` pref** in `prefs.json` and **`filter sweepers on|off` is
  `zc.fwd_sweep`**, both default on. Written after `twin`, in that order, on or off, as ZephCore
  1.19.2 does, and always read. A file without a key reads as on, which is also what ZephCore does.
  Room server files carry both keys too, as ZephCore's do.
- **Replies are heard from the receive log, not the dispatcher.** ZephCore resets a pair in
  `onRecvPacket`, after the receive delay a flood waits; EmberMesh does it when the frame is
  received, which is up to that delay earlier (a fraction of a second to a few seconds). A reply
  that comes in over a bridge resets its pair as one off the air.
- **Saves can repeat.** A save after a pair dies or revives is retried every 60 seconds for as
  long as the flash write fails, and a forged reply (anyone can send a `RESPONSE` that names the
  two hash bytes) can revive a dead pair, so an attacker in range can cause up to one save a
  minute. ZephCore does the same; the write is at most 1,924 bytes.
- **Bridge replies are noted when queued.** A reply that comes in over a bridge resets its pair
  when the frame is queued for the mesh, before the bridge delay, not when it is later sent.
- **No `DEAD` and `FLT` console lines.** ZephCore's packet-logging builds print a line for every
  refusal, every tracked request and every change of a pair, and the table hourly. EmberMesh has no
  such build; `filter dead` and `filter top` show the same state.
- The filter of ZephCore 1.19.1 and later replaces ZephCore 1.19.0's unannounced one (an `idkfa`-locked blacklist with a
  per-pair hourly limit); EmberMesh never had that one.

## Repeater twin guard (ZephCore 1.19.1)

The LoRa payload CRC protects the last two payload bytes weakly, so a frame damaged there can pass
as good. A damaged copy has a new packet hash, so a repeater would flood it mesh-wide as a new
packet, and recipients would drop it on the MAC check. This is ZephCore 1.19.1's twin guard, ported
rule for rule (stock MeshCore has nothing like it): a repeater (the bridge and uplink repeater
images too) does not forward a flood of an encrypted payload type (`REQ`, `RESPONSE`, `TXT_MSG`,
`GRP_TXT`, `GRP_DATA`, `ANON_REQ`, `PATH`) when a payload it forwarded in the last 60 s has the same
type and length, differs in 1 to 24 bits, all of them within the last 20 bytes (the bytes before
them match, by CRC-32), and was received at least twice on paths without this node's hash. A node
whose own first copy was damaged has heard the original once, so it never refuses the genuine
packet. The commands are in the [CLI reference](cli.md#twin-guard-repeater).

- **On by default**, as in ZephCore. `twin.guard` is the `zc.twin` pref, so a ZephCore file keeps
  its setting both ways. Only the repeater has the commands; the other roles reply as to an unknown key.
- **Order.** After the hop limits, the region map and `loop.detect`, and before `flood.advert.gap`,
  `flood.rate`, the request rate limit and the dead-pair filter (ZephCore's order: the guard, the
  role's own rules, then the dead-pair filter). A refused twin leaves no record in any of them. A
  packet is remembered only once every rule has let it through.
- **Table.** 16 forwards of 32 bytes each (a CRC-32 of the payload before its last 20 bytes, those
  20 bytes, the type, length, time and a count), 512 bytes of RAM, the oldest overwritten. Nothing
  is saved. Every flood copy is counted, duplicates included, before the seen table.
- **The CRC-32** is the IEEE one (as ZephCore's `crc32_ieee`), computed bit by bit to keep the table
  out of flash.
- **No `TWIN` console line.** ZephCore prints one per refusal in packet-logging builds; EmberMesh
  has the count only (`get twin.guard`, zeroed by `clear stats`).
- Damaged-packet recovery (the companion's `dmg` feature) is a companion-only receive path and does not
  meet this: the guard acts only in the repeater's forward decision.

## Repeater request rate limit (EmberMesh)

A client that polls a repeater through the mesh every few seconds, or retries a login in a loop,
puts every repeater on the way on the air again and again, whether or not the target answers (the
dead-pair filter above only acts on requests that go unanswered). The repeater limits how fast it
forwards the same kind of request. This is EmberMesh's own rule: it is not in ZephCore or MeshCore.
The commands are in the [CLI reference](cli.md#request-rate-limit). It is **on by default**, so it
changes what a repeater forwards compared with ZephCore.

- **The rule.** Each kind of request has a bucket of 20 requests that fills by one every 30
  seconds (a full refill takes 10 minutes). A request with an empty bucket is not forwarded. A
  client that sends every 3 seconds gets 20 requests through at once and then 1 per 30 seconds: 140
  in the first hour, against 1,200 offered. At about 0.65 s of airtime per frame, that is 2.2% of
  the airtime of each forwarding repeater, instead of 21.7%.
- **The kinds** are read from raw bytes of a flood packet: a `REQ` by source byte, destination byte
  and payload length; an `ANON_REQ` that has been forwarded by the first hop of its path (up to 3
  bytes of it, and the hash size), the destination byte and the payload length; an `ANON_REQ` heard
  directly from its sender by the destination byte, a zero-hop mark and the payload length. A login's
  sender key is not part of it, so a client that rotates its key does not escape.
- **Scope.** Only flood `REQ` and `ANON_REQ` this repeater would forward. Requests addressed to this
  repeater, text messages, channel messages, path returns, responses, ACKs, adverts, control and trace
  packets, direct-routed packets, a `REQ` shorter than 2 bytes and an `ANON_REQ` no longer than a
  public key are never limited or tracked.
- **Order.** After the hop limits, the region map, `loop.detect`, the twin guard, `flood.advert.gap` and
  `flood.rate` and before the dead-pair filter. A request an earlier rule refuses costs no token. A
  request the limiter drops never reaches the dead-pair filter, so it does not count as one of the
  pair's requests and does not use up the pair's hourly probe. A request the dead-pair filter then
  refuses, by either of its rules, gets its token back.
- **32 kinds are tracked**, 10 bytes each. A new kind takes a free slot, else the one with the most
  tokens (the first among equals); a kind that is being limited is evicted last. A kind idle
  for 10 minutes is forgotten. The clock is seconds of uptime on a 16-bit counter.
- **Nothing is saved.** The table is empty after a restart: the 10-minute horizon is shorter than
  most restarts, and a saved table could only hold a client back after its reboot.
- **`filter rate on|off` is the `zc.req_lim` pref** in `prefs.json`, default on. EmberMesh writes
  `req_lim:0` only while it is off, so a node with it on keeps a ZephCore-identical file, and always
  reads it. Off empties the table. `clear stats` zeroes the counters. Every other `filter` reply is
  ZephCore's, including its error text.
- **Not a defence against an attacker.** None of the bytes a kind is read from is authenticated.
  A sender in range can copy a victim's source, destination and length and so use up the victim's
  bucket at this repeater (and only here), which slows the victim's requests. A hostile client can
  evade the limit by varying its first hop or its payload length. Zero-hop logins from different
  neighbours with the same target and length share one bucket. It is meant for clients that
  misbehave by mistake.

## GPS guard (ZephCore 1.18.3)

A GPS can be fooled (spoofing, jamming, a receiver's own bad fixes), and a node trusts its GPS for
its position and its clock. ZephCore 1.18.3's GPS guard checks both, and EmberMesh ports it rule
for rule: the commands and replies are in the [CLI reference](cli.md#gps), checked byte for byte
against ZephCore built with the guard. Stock MeshCore has nothing like it.

- **On by default, on every image with a GPS** (Heltec T1 and T096, LilyGo T-Echo and T-Deck,
  SenseCAP Solar P1, Heltec T114, Wio Tracker L1, WisMesh Tag, ThinkNode M3 and M1, T-Echo Lite, Seeed T1000-E). ZephCore's release builds leave the guard out
  (`CONFIG_ZEPHCORE_GPS_GUARD` is off), so on ZephCore the commands answer `Unknown command` and
  every fix is taken as it comes. `gps guard off` turns it off here. On an image without a GPS the
  commands answer `Unknown command`, as on ZephCore; with a GPS that did not answer at boot,
  `Error, gps guard not supported`.
- **The rules.** A fix needs 4 satellites, an HDOP of 4.0 or better and coordinates on the
  Earth. On a repeater, room server or sensor it must lie within the fence (`gps fence`, 1000 m by
  default, 0 = no fence) of the configured position (`set lat`, `set lon`, `gps setloc`; `gps ref`
  shows it; a companion has no fence). A fix that moved faster than 250 km/h from the last trusted
  one is refused, and a new place is trusted after 5 fixes, each in a different GPS second, within
  100 m. A refused fix restarts the receiver's count of good fixes; a settling one counts towards
  it, but the position, its satellite count and the clock wait until the guard trusts it (`gps`,
  `gps diag` and the screen show the last trusted fix, as ZephCore's `current_pos`).
- **Fixes the guard never sees.** A fix whose `GGA` has no HDOP that parses, or a `GGA` or `RMC`
  without its partner of the same second, is ignored: it neither counts towards the good fixes nor
  restarts them. This follows Zephyr's NMEA layer, which feeds ZephCore: it publishes a fix only for
  a `GGA` and an `RMC` of one second and drops a `GGA` whose HDOP does not parse (checked against
  a Zephyr checkout of `drivers/gnss/gnss_nmea0183.c` and `gnss_nmea0183_match.c`, not the exact
  revision ZephCore pins).
- **The clock.** A GPS time is taken only between the build date minus one day and ten years
  after that. While the clock itself is outside that window (unset, after a power loss without a
  battery-backed clock), the 10-minute limit does not apply then, as in ZephCore, so do not count
  on it to hold off a bad GPS before the clock is set (see the next point for what EmberMesh does
  instead). EmberMesh then takes a time only up to two years after the build date (the mesh time
  sync's bootstrap ceiling, `BOOTSTRAP_MAX_AHEAD_SECS`), not ten: a later one is refused as out
  of range (`rej range`), so a spoofed GPS cannot put an unset clock years ahead. ZephCore takes
  any time in the ten-year window. With `gps guard off` every time is taken, as in ZephCore. Once the clock is in the window, a GPS time is
  taken at most 10 minutes from it the first time, and after that only within the drift since
  the last GPS set (5 s plus 100 ppm). EmberMesh also never sets the clock to a time
  before the build day itself (as for `time` and the app), and checks that first: a GPS time in
  the day before the build day is not taken and the guard does not see it (ZephCore takes it and
  anchors its drift check on it). When the GPS keeps the same refused offset (within a minute) for
  an hour, `gps guard` shows `ALERT gps-clk`, and `gps guard accept` sets the clock from the
  current trusted fix. EmberMesh sets it at the role's next GPS poll rather than at once; if the
  clock is set by hand (`time`, `clock sync`, the app) before that, the accept is void and the
  GPS time is judged against the new clock like any other. The accept is not a new fix:
  `gps`, `gps fix` and `gps diag` keep showing the last fix's age (ZephCore resets the age that
  `gps` and `gps diag` show, though not `gps fix`'s). A refused time does not set the clock, and a phone's time is taken again;
  the GPS blocks a phone's time sync only once the clock has really taken a GPS time, as
  ZephCore's `gps_time_synced`. The guard records a time it accepted (its drift anchor, `time ok`)
  only once the clock has taken it.
- **A GPS time set on an unset clock is not trusted until confirmed.** It sets the clock (the
  screen, `clock` and the timestamps the node sends show it), but a repeater, room server or
  sensor does not anchor its admin replay floor to it, the uplink does not sign with it, the mesh
  time sync is not held off (it may correct the clock), the phone may still set the clock, and a
  companion's v-contact waits. A repeater, room server or sensor also sends no automatic advert
  meanwhile (neither the first one after boot nor the periodic zero-hop and flood ones), so its
  identity is not dated with a time nobody confirmed; ZephCore sends them. The `advert` command
  still sends, with the same reply. The advert timers run on, and one held advert (a flood one
  if any fell due) goes out as soon as the time is confirmed. The hold ends without
  confirmation too, after 24 hours of uptime from when it began (counted on uptime, not on the
  clock, which may be the spoofed one), or as soon as a mesh time sync step brings the clock
  within 10 minutes of the GPS time; that only lets the adverts go again: the time still
  anchors no replay floor and is not signed with until it is confirmed. `get meshtimesync` is
  ZephCore's reply and does not show the hold. The companion sends no automatic
  adverts of its own. The GPS time is confirmed by a manual set (`time`, `clock sync`, the app's
  time), by `gps guard accept`, or by the mesh time sync, checked each time the GPS sets the
  clock: at least six senders, each heard for 6 hours or more with at least three adverts (a mesh
  step needs only an hour and two), that are a strict majority of all such senders and whose
  consensus lies within 10 minutes of the GPS time, and never for a time more than two years
  after the build (the mesh bootstrap ceiling). The long tenure means fresh keys made after a
  reboot emptied the table cannot vouch for a spoofed time within hours. Only senders whose
  tenure began before the GPS time was set count (for a time restored at a warm reset, before
  the boot), so keys made once a spoofed time appeared never vouch for it; after a reboot that
  emptied the table, and on a node whose GPS fixes before it hears the mesh, the mesh cannot
  vouch at all and the time waits for the operator. The mesh time sync's table of 32 senders
  also admits at most 8 that are short of that 6-hour, three-advert tenure: past that a fresh
  key takes no free slot, and may only displace another such entry that is farther away (a
  newcomer never displaces an entry as close as it, as in ZephCore), so a flood of fresh keys
  cannot fill the table. Such an entry whose last advert is more than 5 days old (it no longer
  votes) gives its slot back when a new sender is heard, so neighbours that advertised and left
  do not hold those 8 slots for good. ZephCore admits any sender to a free slot. This slows how fast a node
  that just rebooted fills its table (eight at a time, more as those earn the tenure) for the mesh
  step as well; the uplink's corroboration counts the same table as before. On a small mesh, with
  fewer than six long-tenured senders, a node that rebooted without a battery-backed clock stays
  unconfirmed until an operator sets the time or runs `gps guard accept`. Later GPS times that
  agree with the clock it set confirm nothing. A confirmed GPS time past two years after the
  build moves the admin replay floor but is not signed with (as for a retained clock). ZephCore
  trusts the first GPS time on an unset clock at once, so a spoofed GPS could push the replay
  floor years ahead. This holds with `gps guard off` too; no CLI reply changes. The state
  survives a warm reset: the retained clock block marks such a time (another magic word), and
  after the reset the clock comes back to it but it still anchors nothing, automatic adverts stay
  held, and it waits to be confirmed as before. The mark is kept from the moment the clock is
  restored, so a second reset during boot does not lose it. An image without a GPS (a KISS image,
  a board whose GPS is not fitted) given a marked block does not trust that time either, and
  keeps the mark until the clock is set by hand. A block from an older image has no mark and is
  trusted as that image trusted it; an older image given a marked block does not restore the
  clock at all (it boots unset).
- **The drift is also counted from a fixed point.** ZephCore restarts the 5 s plus 100 ppm budget
  at every GPS time it takes, so GPS times a few seconds off each could walk the clock away by
  minutes an hour. EmberMesh also checks each GPS time against the first one taken after a manual
  set or `gps guard accept` (the time set, not what a clock slewing back to it shows), carried
  forward by the uptime: it must lie within 5 s plus 100 ppm of the time since then. The point
  moves on to the time then taken after a day, or when a GPS time is more than 10 minutes plus
  the budget off it (the point is stale: the millisecond clock wrapped, which no walk can reach).
  A refusal reads as ZephCore's, `rej step <s>s` with the step from the clock.
- **A manual clock set resets the drift check.** `time`, `clock sync` and the app's time let the
  next GPS time move the clock by up to 10 minutes again. The mesh time sync does not, so whoever
  can nudge the mesh time cannot reopen that window. ZephCore 1.19.1 resets it through
  `time_sync_report`, which does something only on boards with a screen; EmberMesh resets it on
  every board, so a manual fix of the clock is never held against the GPS.
- **Fail-closed edges.** A fix with a coordinate that is not a number, or whose distance to the
  fence centre or the last trusted fix cannot be measured, is refused (ZephCore lets a NaN pass
  its comparisons). A configured position that is not on the Earth (out of range, not finite) is
  no fence centre: the fence is off, as for 0, 0; `gps ref` still shows it as set. A fix counts
  towards the 5 only 0.9 s after the last one that did, so a burst of fixes with made-up GPS
  seconds cannot make a place trusted at once (ZephCore counts by GPS second alone). No honest
  receiver, and none of the conformance vectors, sees a difference.
- **Saved as ZephCore's keys**: `gps.guard` (1 on, 0 off) and `gps.fence` (metres; -1 is the
  build default, 1000 m), after `gps.ffix`, and always read. A guard build of ZephCore writes both
  always; EmberMesh writes them only when one is not the default, so a node that never touched the
  guard keeps a ZephCore release's file byte for byte. A file from a guard build reads the same in
  EmberMesh, and a release build of ZephCore ignores the two keys. Out-of-range values read as
  ZephCore reads them on the device (a `guard` that is not 0 or 1 is on, a `fence` outside -1 to
  20000000 is -1). A number beyond 32 bits saturates there, as the device's 32-bit `atol` does,
  so `fence:4294967296` reads as -1; a ZephCore built for a 64-bit host (the conformance oracle)
  cuts it to 32 bits instead and reads 0, a fence of 0 (none).
- **No region box.** ZephCore's build option `CONFIG_ZEPHCORE_GPS_GUARD_REGION` (refuse fixes
  outside a latitude and longitude box, `rej region`) is off by default and has no EmberMesh
  counterpart; the guard's code for it is there, unused.
- **The HDOP is read from the NMEA `GGA` sentence** and cut to tenths (4.09 is 4.0), as Zephyr's
  GNSS driver reports it to ZephCore: read in thousandths, where below zero (even -0.01) or
  above 2^32 - 1 drops the sentence. A HDOP of 65.536 or more is refused here as over 4.0;
  ZephCore keeps only the low 16 bits of the thousandths, so some of those read as a small
  HDOP there. Without a date (`RMC`) a fix's GPS second is its time of
  day, and it has no time for `gps guard accept`.

## Companion v-contact

The companion's v-contact (`v` plus the node name: chat to it runs the CLI, and it brings the
battery alert, the low-battery power-off notice and the restart notice) works as in ZephCore
1.18.3, with these differences:

- **Restart notice labels.** The labels are the ones `get pwrmgt.bootreason` shows, with ZephCore's
  hints (`Restarted: PIN(reset button)`). A panic note there is not repeated in the notice. A reset
  the board cannot name (`Unknown`) gives no notice, as a wake from power-off or a debugger reset.
- **Low-battery power-off with the app connected.** The notice goes out and the node powers off
  about 3 s later (ZephCore: 1 s): the 1 s grace, then the 2 s delay every power-off has. The
  low-battery screen appears at the power-off, about 3 s after the notice; ZephCore draws it when
  the grace starts.
- **A full backup restores.** The MeshCore app exports the v-contact as an ordinary contact, so
  a full node's backup holds one entry more than the table. Restored onto another node, or after
  a key change, that entry is a foreign key, and the app stops the restore at the first
  `ERR_CODE_TABLE_FULL`. With the table (or the contacts file) full, a new chat contact whose
  name is `v` plus text is answered OK and not stored, and it never overwrites the oldest
  contact. ZephCore refuses it. While there is room it is stored like any contact, as in
  ZephCore. A real contact named `v...` added to a full table is therefore dropped without an
  error.
- **Low-battery alert on two cells.** The LilyGo T-Beam 1W reports two cells in series (6000 to
  8400 mV), so there `set v.batteryalert` takes up to 10000 mV and the default is 7000 mV. A reading
  below 4000 mV counts as no battery, and the alert can come again once the battery has risen 300 mV
  above the threshold. ZephCore, which has no T-Beam 1W, has 5000, 3500, 2000 and 150 mV for every
  board, as EmberMesh has on the others.
- **Boards that cannot see a charger** (every ESP32-S3 but the T-Deck). The low-battery alert counts
  them as running from the battery, as ZephCore does. The automatic power-off never acts on them;
  ZephCore counts them as running from the battery there too.
- **Long replies** are cut into 150-byte messages as in ZephCore, but a cut never splits a UTF-8
  character: it moves back to the character's first byte. A notice held while the clock is not
  set is cut to 127 bytes the same way (ZephCore cuts at a byte); today's notices are all ASCII.

Worth knowing, the same as in ZephCore:

- A private key fetched with `get prv.key` through the v-contact waits in the offline queue, as a
  message, until an app syncs it.
- After the app's key import, the v-contact gets its new key at once (the app is told to drop
  the old contact and gets the new one). After CLI `set prv.key` it keeps the old key until the
  next reboot; the app may then still list the old v-contact beside the new one.
- A low-battery notice can be lost: with the clock not set it waits for a time source that may
  never come before the power-off, with the v-contact hidden by the app it is queued without a
  prompt, and if the app disconnects during the grace it is not fetched.

## T-Deck on-device UI

The LilyGo T-Deck companion has its own chat screens. ZephCore
and upstream MeshCore have no such UI for this board in their companion firmware, so these follow
from it:

- A direct message sent from the T-Deck's screen waits for its ACK like one from the app. When the
  ACK comes back, a connected phone app may get `SEND_CONFIRMED` for a tag it never saw (apps
  ignore an unknown tag). Messages sent from the screen are not shown in the app.
- A text message (plain text) or channel message the phone app sends through the node is shown on
  the screen as your own message, marked "You via phone", with the delivery state of its ACK (a
  direct message) or "Sent" (a channel message), and it is stored on the card like one typed on the
  device (the backup's `message` line has `"direction":"out"` and `"app":true`). The app's own
  retry of a direct message (same timestamp) is not shown twice. This is one way only: the
  app's companion protocol is unchanged and a message typed on the screen is not pushed into the app.
  CLI exchanges (`TXT_TYPE_CLI_DATA`) the app sends are not shown.
- Without a microSD card, the device's message history is kept in RAM only and is lost on reboot.
  With a card in use, the history is kept in an encrypted journal on the card instead, and its
  newest 1000 messages come back on the screen after a reboot (see below). Either way its unread
  counts are the device's own: reading on the screen does not mark anything read in the app, and
  the app draining its offline queue does not clear them.
- The Radio section of the screen (the COARSE UI) has a packet log: the last 64 packets the node
  received, newest first, with their type, sender (the hex key prefix or hash the packet shows
  in the clear; a matching contact only as a guess beside it, such as `b0 (Bob?)`, because the
  packet is logged before it is verified and a one-byte hash is shared by many keys), hops, SNR,
  RSSI and time. It is kept in RAM
  only, holds no packet contents, and is separate from the repeater's `log` command and the app's
  `LOG_RX_DATA` pushes, which are unchanged.
- Settings on the device: the Settings pages edit the node's live settings. Each one with a CLI
  command is changed by running exactly that command (`set name`, `set radio`, `set tx`,
  `set af`, `set path.hash.mode`, `set multi.acks`, `set radio.rxgain`, `set rxduty`,
  `set cad.auto`, `set cad.offset`, `set probe.interval`, `set cad.busycap`, `set repeat`,
  `set ble.name`, `set v.contact`, `set v.batteryalert`, `set flood.retry`,
  `set flood.retry.wait`, `dmg on|off` and `set dmg.all`, `set meshtimesync`, `set tz.offset`,
  `set advert.loc`, `set lat`, `set lon`, `gps on|off`, `set gps duty`, `gps firstfix`,
  `set gps standby`, `gps setloc`, `set contacts.overflow`, `set find.allow`, `set find.deny`,
  `reboot`, `poweroff` and `erase`), with the CLI's checks, saving and restart rule; a refusal
  shows the CLI's reply. The settings that only the phone app sets (manual add, the auto-add
  types, overwrite oldest and hop limit, the three telemetry modes, the Bluetooth PIN) are checked
  against the app command's and the prefs loader's ranges and written to the same prefs fields,
  so the app reads back what the screen set; the PIN applies after a restart. Bluetooth on/off
  (the `ble_off` pref, no CLI) applies at once: the node stops advertising and drops a connected
  phone, or starts advertising again, with no restart (the Bluetooth controller itself stays
  initialised, so this saves no power; bonds are kept). The default flood scope is shown, not edited. A part the board
  lacks (a GPS, a switchable FEM) is refused before its CLI line, because some of those lines
  store the value even when they answer "unsupported". The factory reset is the CLI's `erase`.
  The radio presets are the MeshCore community's suggested regional ones (without the deprecated
  ones); a preset's path hash size is not set from the screen. The TX power stays within -9 dBm
  and the board's cap. `set tz.offset` takes hours; the screen steps in minutes and sends hours
  with two decimals.
- The quick settings shade: Q (where no text is being typed) or a swipe down from the status bar
  opens a panel over the current screen with tiles for Bluetooth, GPS and a flood advert (each
  only when the node offers it), a brightness slider and a line with the battery, the time and
  the Bluetooth link. The tiles run the same settings as the Settings pages (`ble_off`, `gps
  on|off`); turning Bluetooth off while a phone is connected, and the advert (it transmits), ask
  first. The slider lights the backlight while it moves and saves with Enter or when the finger
  lifts (the `bright` pref, same steps as Settings); closing the shade without saving puts the
  saved brightness back. There is no mute tile (the node has no such setting) and no WiFi tile.
- The display prefs `scr_off` (screen timeout, 5-300 s, 60 s when unset), `bright` (10-100 %,
  full when unset) and `wake` (wake the screen on a message while no app is connected) are
  ZephCore's keys; the T-Deck edits and uses them. The Heltec T1 and T096 use `wake` too (below),
  also while an app is connected. The backlight has 16 steps, so the brightness goes in steps of
  about 6 %, and the lowest setting is still lit. `msg_lt` (the message light) is not offered: the
  T-Deck has no LED.
- **A channel that changes under an open chat.** When the phone app puts another channel in the slot
  of the open chat (or gives the channel another name or secret), the screen closes the chat, drops
  the unsent text and says "Channel changed". A text that still waited to go out fails instead. The
  messages of the old channel stay in the chat of that slot. The text of one goes to the new channel
  only when you select "Send as new" and confirm it: the screen asks first and names the channel of
  now. After a restart the T-Deck cannot tell which channel an older message went to, so it asks for
  each of them.
- **One unsent text is kept** in RAM when you leave a chat, and is there again when you open that chat
  again. A text in another chat replaces it. A restart loses it.
- The chat view puts a day divider ("Today", "Yesterday", a weekday within the last week, else
  the date) above the first message of each day, while the node's clock is set. Days, like every
  time on the screen, follow the time zone (next item): the divider changes at the zone's
  midnight, not at midnight UTC.
- **Time zone.** Every time the screen draws (the clock, the chat times and day dividers, the
  times in the lists and on Home, the message details, the card's last backup, the packet log)
  is shown in a time zone. Settings, Mesh, "Time zone" picks one of 49 named zones (the common
  ones, west to east from UTC-11 to UTC+14, each with its daylight saving rule: the US and
  Canada, the EU and the UK, Chile, Egypt, south-east Australia and New Zealand, and the zones
  with none, such as Arizona, Hawaii, India, Nepal and Japan), or "Manual offset", the default.
  The node does the sums itself: no network, no database file; the rules are the current ones,
  and a date before a rule last changed may show an hour off. The Manual offset row
  below it is `tz.offset`, and is the one in effect only while the zone is "Manual offset" (the
  row is greyed otherwise). The zone is saved as `zc.tzn` in `prefs.json`: a zone id of the
  screen's list (append-only: ids never change), written only while a named zone is chosen, so a
  file with "Manual offset" is byte-identical to ZephCore's. Builds without the on-device UI
  ignore the key and never write it. `set tz.offset` (the phone app's, the USB console's, the
  screen's offset row) sets the zone back to "Manual offset", so the offset that was set takes
  effect; its replies and `get tz.offset` are unchanged and show the manual offset, even while a
  named zone is in use. Times on the air, in the message store and on the card stay UTC.
- When the screen times out, the panel is turned fully off (its sleep mode), not only its
  backlight.
- **Power saving.** The T-Deck saves power while the screen is off and while the GPS is not in
  use:
  - *Touch.* The touch controller sleeps while the screen is off, so a touch no longer wakes the
    screen; a key, the trackball or a new message (with `wake`) does, and touch works again as
    soon as the screen is on. (An older firmware flashed while the controller sleeps does not wake
    it: turn the T-Deck off and on once.)
  - *Keyboard.* While the screen is off the keyboard is read every 100 ms instead of every 15 ms
    (a key still wakes the screen), and its backlight is turned off. The keyboard's own firmware
    does not report its backlight, so the light stays off when the screen comes back: Alt+B turns
    it on again, as before.
  - *GPS.* A u-blox module that answers the version query is put into its software standby when the
    GPS is turned off, and between the fixes of its periodic mode (every 300 s unless `gps period`
    says otherwise). Any other module keeps running then, as before. The u-blox wakes on the next
    use, and the firmware then sets it to one fix a second with only the NMEA sentences the node
    reads. The setting is not saved in the module, and nothing about the GPS commands or their
    replies changes.
  - *USB power.* A battery reading above 4.30 V means the T-Deck runs on USB power: the status bar,
    the quick settings shade and Settings show "USB" instead of a percentage. For about 6 s after
    the cable comes out, while the cell voltage settles, the status bar and the shade show "--" and
    Settings shows "Settling". With the screen on the battery is read every 2 s, so a cable shows
    about 2 s after it goes in or comes out; with the screen off it is read every 30 s, and again
    within a second of the screen coming on. The voltage and percentage shown change at most every
    30 s otherwise. The node now knows it is on USB power: `power` answers `ext:yes` (it said
    `ext:no` before), and the low-battery alert (`v.contact on` with `v.batteryalert`) works on
    battery. Before, the T-Deck could not tell and never sent the alert.
  - *CPU clock.* The image runs at 240 MHz as before; a build with `EM_TDECK_CPU_MHZ=160` (or
    `80`) runs the CPU slower, for less power at the cost of slower drawing.
- **Firmware updates.** The T-Deck takes updates only through its own "Firmware update" app:
  the user turns on Web upload, which joins the saved WiFi and shows the upload page's address
  with a one-window code (the address `http://<address>/u` and, on its own row in large type,
  the code `K7QM-2XPA`: eight letters and digits that cannot be mistaken for each other, easy
  to type; a QR code of both on request) on the screen. Five wrong codes from one
  address shut that address out for the rest of the window; twenty from all addresses together
  close the window as if turned off on the device (an upload already running with the right
  code finishes first), and the device and the page then say that someone on the network may
  be trying codes. The next window has a new code. A browser on the same network uploads the
  `.ota` file, and the image is installed only after the user decides on the device (a signed,
  newer image: Restart now or Later; anything else: typing the first four characters of its
  SHA-256 within two minutes). After "Later" the user can still discard the installed image; the
  T-Deck then takes no other update before a restart and says "Restart the T-Deck first." (over
  Bluetooth the refusal has the code for busy). The decision lights the screen if it was dark, and a decision
  with the two-minute limit keeps it lit until it is answered. The code is valid only while
  that window is open, but it is part of the address the user opens: the page removes it from
  the address bar and the history at once, though a browser may still keep it (in its history,
  a synced tab, or the address typed), so treat it like the screen itself and close the window
  on the device when done. A page left open stops checking after a few unanswered requests or
  any refusal, and asks for the code again rather than sending an old one into a later window. Bluetooth updates are refused while the Bluetooth PIN is the default
  one. In a build without the live hotspot (below), `start ota` answers `Err: no OTA in this
  build - flash over USB`, as before the T-Deck had WiFi; no build reboots into the OTA hotspot
  mode of the other ESP32-S3 boards. The WiFi name and password typed in the
  app's settings are saved as ZephCore's `wifi.ssid` and `wifi.pwd` in `prefs.json` (a
  password of at most 63 bytes, the size the file keeps); the update URL and its expected
  SHA-256 go to `/handheld_ota`, a file of this image only. Check for update fetches the
  package the saved URL points at (`http` or `https`, up to five redirects), reads its header
  and shows its version; Install downloads it into the same install path as an upload, with
  the same decision on the device. A download that stalls resumes up to three times, only when
  the server gave a strong `ETag` and answers the resume with exactly the missing bytes.
  Responses with chunked or compressed bodies are refused. Over `https` the server's
  certificate is not checked: a signed image is protected by its signature, an unsigned one is
  installed only when the saved expected SHA-256 matches, and the decision sheet says the
  server was not verified. The URL is never logged.
- **Live hotspot (feature `handheld-hotspot`, on in the T-Deck image `cargo xtask build` makes).**
  A T-Deck built with it can run the web upload window on a WiFi network of its own instead of the
  saved one: SSID `EmberMesh-OTA`, address `192.168.100.1`, always WPA2 with a fresh 16-character
  key from the hardware random source (it never runs open, and without a key it does not
  start), without a reboot and next to Bluetooth. The update app's Hotspot row turns it on and
  off and shows the key and the window's address with its code. In such a build the CLI
  changes, on the T-Deck only: `start ota` opens the hotspot window and answers
  `Started: http://192.168.100.1/update (WPA2 key <key>)` (the code is on the device's screen
  only), `OTA already active` while that hotspot is open, and `Error starting OTA: -5` whenever
  anything else is open or running (a window the user opened, an upload, a staged image, a
  download): the CLI never takes over or switches a window the user opened. `stop ota` answers
  `OTA stopped` for the hotspot `start ota` opened, and `OTA not active` otherwise, also while
  an upload runs (it never cuts one short). Turning the Hotspot row on while the hotspot
  `start ota` opened is up hands it to the device, with a new key and a new code (devices that joined
  with the old key are dropped): `stop ota` then answers
  `OTA not active`. Without the feature the replies above stay.
  `start ota` and `stop ota` are local only on the T-Deck (the USB console and the app's CLI
  command): a contact with remote-CLI permission gets `Unknown command`, as for the other
  commands outside upstream's remote companion set, and the reply that carries the key is sent
  to the asking link only when that link is trusted, as `get prv.key` is. Every
  close of a hotspot window (on the device, by `stop ota`, after 10 minutes without upload
  progress, 20 minutes in all, or too many wrong codes) stops the hotspot and wipes its key.
  Check for update is refused while the hotspot is on: the download needs the saved network.
- **Bluetooth updates.** The T-Deck also takes an `.ota` package over Bluetooth, from a paired
  device, into the same install path and the same decision on the device. This changes, on the
  T-Deck only:
  - *Companion protocol, the PIN.* `CMD_SET_DEVICE_PIN` answers `RESP_CODE_DISABLED` on every
    link (Bluetooth, USB and TCP), and `CMD_DEVICE_QUERY` reports `ble_pin` as 0 on every link.
    The PIN is set and shown on the device only (Settings, Bluetooth, PIN): an update is taken
    only from a bond made while the PIN was one of the user's own, which an app must not be able
    to set.
  - *GATT.* A new service (`e1f40001-6d2b-4c51-8f0e-3a9b7c5d2e10`) at handles 27 to 36, after
    NUS; handles 1 to 26 are unchanged, so the phone app keeps its cached handles. Every
    attribute of it needs an authenticated (paired) link. A phone bonded before gets one Service
    Changed indication, as for any change of the table; on Android the MeshCore app then gets no
    replies on that first connection (it shows "Syncing" and times out) until it is disconnected
    and connected again, once. The service is not advertised.
  - *Advertising.* While a device is connected, the T-Deck goes on advertising, non-connectable
    and scannable, once a second, with the same data, so a browser on the same phone can find it
    for an update. No second device can connect. The T-Deck stays visible to scanners while
    connected (ZephCore stops advertising then).
  - *A new file.* `/ble_ota_trust` lists the bonds made while the PIN was not the default
    (address type and address, and an 8-byte one-way tag of the bond's keys, never the keys);
    only those may update, and only while the stored bond still has those keys, so a bond
    replaced under the same address is never trusted. Bond records are unchanged. It follows
    the bonds: a new pairing replaces its entry, an evicted bond loses it, a factory reset
    empties it, and a damaged file, or one of the earlier format without the tags, trusts no
    bond. A device paired while the PIN was
    123456 must be forgotten and paired again after the PIN was changed and the T-Deck
    restarted.
  - *An update lock in RTC memory.* Three failed Bluetooth uploads, or any discarded update,
    lock Bluetooth uploads until the user allows them again on the update screen. The lock and
    the count are kept in a retained RTC word, so a software reset or a crash does not clear
    them; a power-off does.
  - *Logs.* The Bluetooth stack logs only its warnings and errors: its other lines name the
    connected device by its full address.
- **Apps from the card (feature `lua-apps`).** The T-Deck runs small Lua programs from the microSD
  card, one at a time, each after the user allowed it and its permissions on the device; see
  [Lua apps on the T-Deck](develop/lua-apps.md) (for users: [guides/lua-apps.md](guides/lua-apps.md)). An app can only propose a message: the device
  shows the recipient and the text, and sends it after the user presses Send. While an app is open the
  WiFi is off. The approvals are in 16 new files in the internal flash, `/lua_ok0` to `/lua_okf`;
  other firmware ignores them. An app takes about 25 KiB of internal memory while it is open; without
  that much in one piece it does not open, and a page says so. An app with the permission `location`
  can read the device's GPS position (exact, with its age) while the GPS is on (the Settings switch, `gps on`,
  or the window of `gps once`); with the GPS off it gets none. It cannot switch the GPS on, and
  `node.info()` never has the position. An app with the permission `sound` can play tones on the loudspeaker while it is open. The user sets how loud
  in Settings, Sound; the level is in a new file of 4 bytes, `/tdeck_snd`, not in `prefs.json`, and other
  firmware ignores it (a missing or damaged file is the level Low). When it cannot be written, the quieter
  of the old and the new level holds until the restart. An app with the permission `background` goes on when
  the user leaves it, also with a dark screen, until it is closed, another app is opened, the WiFi is turned
  on, a phone is being paired, an update needs a decision or the node restarts. It keeps its internal memory,
  gets at most a tenth of the processor, and can neither show anything, play a tone nor ask to send. The
  status bar then has the mark `APP`. While an app has the screen,
  Shift+$ closes it, and so does Alt+Backspace on a keyboard whose firmware can say which keys are down
  (June 2025 or later): after a Backspace in an app the T-Deck asks it. Before a restart or
  a power-off the T-Deck closes the app and saves its data, in the time the card has for that. Nothing on air, in the
  companion protocol, in the CLI or in the files that other firmware reads
  changes: an approval has room for the new
  permission bits already, and approvals from before stay valid.

### The microSD card

The T-Deck companion keeps an encrypted store on a FAT32 microSD card (`EMBER/` at the card
root, one folder per node identity), after you allow it once on the device. ZephCore and
MeshCore do not use the card. What this changes:

- **The message history, contacts and channels go to the card**, encrypted with a key derived
  from the node's private key (only this node can read them). The internal flash keeps what it
  always kept (the contacts chunk files `/contacts3.NNN`, `channels2`, `prefs.json`), in the
  same format as on any other companion.
- **Up to 2 seconds of journal can be lost** on a power cut (records are written in batches of up
  to 8, after 2 s at most, sooner when the screen is idle). The manifest is committed every 5
  minutes while messages come in and before every reboot or power-off; records written after the
  last commit are recovered at the next start.
- **A rollback counter file, `/sd_ctr`**, is kept on the internal flash (an EmberMesh-only file,
  like `/find_acl`): for up to 8 cards, the highest store counter this node saw committed on
  each. A card whose store is older (an old copy put back) is held read-only until you accept it
  on the device; so is a card whose store index had to be rebuilt (both index files damaged),
  because its age cannot be checked then. Limits, by design (the file is small and the internal
  flash is written rarely):
  - **8 cards.** A ninth card pushes out the one used least recently; a copy of that card put
    back later is not recognised as older.
  - **A 10 to 15 minute window.** The file is written at most every 10 minutes, and the store
    commits every 5 minutes while messages come in, so a copy of the card taken within the last
    10 to 15 minutes before it is swapped back may not be noticed. A reboot or power-off from
    the device commits first, but the file itself may still be up to 10 minutes old.
  - A factory reset removes it with the rest of the volume.
- **Damaged data is skipped, not fatal.** Data on the card that fails to authenticate (damage,
  or a change made on a computer) is left out of the history and of backups; the Storage screen
  says some stored data is damaged, and a backup records each skipped range as a `damaged` line
  (see [flashing.md](flashing.md#the-t-decks-microsd-card)).
- **The oldest history goes only for a small reserve.** The device deletes the oldest pieces of the
  history when less than 64 MiB, or less than 10% on a card under 640 MiB, is free, and only when that
  is enough to get there: files of the user that fill the card do not cost the history. A full card is
  not treated as a broken one: the store stays in use, a snapshot of the contacts or channels that
  does not fit is left out (the one before it stays), and the screen says "Card full" once. See
  [flashing.md](flashing.md#the-t-decks-microsd-card).
- **A reboot or power-off from the device writes the latest contacts and channels to the card**
  (it waits up to 4 seconds for that, less when the list is short), after the waiting messages
  and a commit. A backup that is running then is stopped and deleted.
- **Backups** are `BACKUPS/BACKUPnn.AGE` at the card root: age files (passphrase recipient) that
  hold one JSON Lines export of the node's contacts, channels and messages (and, only when you
  ask for it, its private key). The device shows the 8-word passphrase once. The time of the
  newest backup is kept in the card's encrypted manifest, so the Storage screen still shows it
  after a restart (the manifest format went to version 2 for it and for the message counts;
  version 1 folders are still read and are rewritten as version 2 at the next commit). **No way
  back:** firmware built before version 2 cannot read a version 2 manifest. It treats both
  manifests as damaged and rebuilds the index from the files (the history and snapshots stay,
  the backup time and the message counts are lost, and the card is held as possibly older until
  you accept it). See [flashing.md](flashing.md#the-t-decks-microsd-card).
- The message count on the Storage screen counts messages only, not the delivery and mark-read
  records the journal also holds.
- **The card's folders can be looked at on the device** (Storage screen, "Browse files"): names,
  sizes and sub-folders, read-only. No file is opened or changed, and nothing of the list is sent
  anywhere. The names are the 8.3 short names (`UTILIT~1.LUA`), other characters show as `?`, and at
  most 200 entries of a folder are listed. A damaged folder is reported and does not stop the
  message history.
- The card's FAT timestamps are fixed at 2000-01-01 (the node has no reliable calendar).

### Keeping extra contacts on the card (opt-in, off by default)

With a microSD card, the T-Deck companion can keep the contacts that do not fit its internal
table on the card. This is off until you turn it on, from the Storage screen ("Keep extra
contacts on the card"), or with `set contacts.overflow on` (`get contacts.overflow`; see
[cli.md](cli.md)). It takes effect at once, with no restart, and is saved as `zc.ovf:1` in
`prefs.json` (written only while on, so a file with it off is byte-identical to ZephCore's;
ZephCore ignores the key, and a file without it reads as off).

- **Off:** the node behaves as MeshCore does. The "overwrite oldest" auto-add option is
  honoured, a full table drops what it overwrites, and nothing is brought back from the card.
  The card still gets a copy of the contacts for backups. Contacts that only the card holds
  (from an earlier time with the setting on) are not deleted: they are loaded at boot and
  written back untouched with every snapshot, so turning the setting on again restores them.
  If such a contact is heard while the setting is off and the table has room, it is added to
  the table as any new contact would be.
- **On:** a full table always makes room for a new contact, whatever "overwrite oldest" says: the
  least recently heard non-favourite contact moves to the card instead of being lost. A contact
  that only the card holds returns to the table when its next advert is heard (it is not
  recalled in any other way), with its stored path and flags.

The internal table, the contacts chunk files on flash and the phone app's view are unchanged
either way.

## Companion routes and ACKs

The companion keeps routes and answers repeated direct messages as ZephCore 1.19.0 does. Stock
MeshCore (1.19.0 too) does neither: every path return replaces the stored route, and every ACK of a
direct message goes back over the stored route. Nothing changes on the air or in the app, and it
works with any MeshCore node on the other side.

- **A route that delivered is kept.** Once a direct message to a contact is acknowledged over the
  route stored for it, a later path return that brings another route does not replace it (what
  the path return carries, such as an ACK, is still taken). The route is let go after two direct
  messages in a row over it get no acknowledgement in the time the app was told to wait, when the
  app resets the path, or when the contact sends a message again because it missed our
  acknowledgement. This covers the eight contacts whose route was proven most recently, is kept in
  RAM only and starts over after a restart.
- **A lost acknowledgement is sent again by flood.** When a contact sends the same direct message
  again (same timestamp) because its app never saw our acknowledgement, the companion floods the
  acknowledgement of that first repeat instead of sending it over the route that lost it. Later
  repeats of the same message are acknowledged over the route again. The last eight messages
  received are remembered. A MeshCore node that receives the flooded acknowledgement answers with
  its route, so the companion learns a fresh route back.

## Companion links

A companion serves the app over USB and Bluetooth (and WiFi TCP on the XIAO ESP32-S3) at the same
time. As ZephCore 1.19.0, a reply (codes below 0x80) goes to the app whose command it answers, in
order, waiting while that app's link is full; every other connected app gets a copy only if its
link has room at that moment, and a copy never waits. Copies are whole frames, but an app that is
short of room can miss some frames of a multi-frame reply, as in ZephCore. Pushes (0x80 and up:
new messages, `MSG_WAITING`, adverts) go to every connected app.

An app that stops reading while it is the one that asked (a program that sends a command over USB
and then holds the port open without reading) holds up every app, as in ZephCore: its reply waits
for it, and no app's command is read until the reply goes out or that app disconnects. An app
that stops reading without having asked holds up nobody: it only misses copies and pushes. A TCP
client cannot do this: its link drops what does not fit and closes after 10 seconds full (see
[Companion WiFi](#companion-wifi)).

What differs from ZephCore:

- **The contact dump goes to the app that asked, and only to it.** A command from another app while
  the dump streams is answered to that app, and the dump goes on to the app that asked for it, paced
  by that app's link. The dump (`CONTACTS_START`, each `CONTACT`, `END_OF_CONTACTS`) is never copied
  to another app, so it does not interleave with that app's own replies. In ZephCore the dump is
  copied to every app, and its rest follows the last command, to the other app.
- **The dump ends when its app leaves.** If the app that asked for the contact dump disconnects
  while another app stays connected, the dump stops there. ZephCore goes on sending it to the
  other apps, and ends it only when the last app leaves.
- **A TCP `CMD_APP_START` leaves the other apps' session alone.** Over TCP it ends a contact dump
  only if the TCP client asked for it, and it leaves the message-sync state (`MSG_WAITING` hold,
  the pending sync) and the signing session as they are. In ZephCore any app's `CMD_APP_START`
  resets them for every app. Over USB and Bluetooth it resets them as in ZephCore.
- **A stored message is confirmed only while the app that got it is connected.** Asking for the next
  message confirms the one before, whichever app asks, as in ZephCore. But if the app that got it
  left, or another TCP client replaced it, before anyone asked again, the node sends that message
  again and does not delete it. ZephCore does so only when the last app has left.
  A USB or Bluetooth app that left and came back counts as the same app until its `CMD_APP_START`,
  which clears the pending confirmation, as in ZephCore.
- **An app's edit of a room server contact keeps the read position.** The node remembers up to which
  post it has read a room. When the app saves a contact (a new name, favourite, path), ZephCore sets
  that back to 0, and at the next login the room sends the posts it still holds again. EmberMesh
  keeps it, as MeshCore does. A contact that is removed and added again starts from 0.
- **A push no app can take waits.** ZephCore drops a push for every app whose link is full. EmberMesh
  sends it to every app with room, and waits only while no connected app has room, so a lone app
  loses no push. An app that is short of room while another takes the push misses it, as in
  ZephCore.
- **A reply whose app left goes out as a push.** When the asking app disconnects mid-reply, the rest
  goes to the apps that have room, and waits while none has (ZephCore drops what does not fit).
  Behind the XIAO ESP32-S3's nested fan-out (USB and Bluetooth, then TCP), "the asking app" is the
  link it asked over: when it leaves, a reply does not wait on the other of USB and Bluetooth.
- **Replies that hold a secret go to the asking app only.** The private key export, `get prv.key`,
  `get wifi.pwd`, `CMD_DEVICE_QUERY`'s reply with the Bluetooth PIN, and the signing replies
  (`CMD_SIGN_START`, `CMD_SIGN_DATA`, `CMD_SIGN_FINISH`) are never copied to another app (ZephCore
  copies every reply, so a TCP client connected at the same time received the PIN), and never go
  to a TCP client (see [Companion WiFi](#companion-wifi), also for the one opt-in exception). If the asking app left, the reply is
  dropped. Every app gets its own `CMD_DEVICE_QUERY` reply when it asks; over TCP the PIN in it is 0.
- **The wired port changes between an app and typed commands without a reboot.** The nRF52840's USB
  port tells the node when a program closes it (DTR), and that ends the session, as in ZephCore. The
  ESP32-S3's USB-Serial-JTAG port and the UART ports (Heltec V3, nRF54L15) do not. With ZephCore's
  rule alone, typed text there is ignored after the first app message until a reboot, and an app that
  connects after typed text is not treated as connected. On those ports EmberMesh starts a typed
  line in an app's session if nothing came for more than 2 seconds before it, and Enter ends the
  app's session; a complete app message ends a typed session. A line with a byte that nobody types
  (0 or above 127) is dropped, so a damaged app message does not run as a command. A terminal that
  is being opened can echo the node's own messages back, so a line that starts with `>`, or that is
  complete within 50 ms, does not run in an app's session either.

## Companion WiFi

The XIAO ESP32-S3 companion (and the RAK3112's, which is the same image on the other board) serves the app over WiFi TCP on port 5000, with upstream's framing, at
the same time as Bluetooth and USB. Setup and security: [companion-wifi.md](companion-wifi.md).
What differs from ZephCore:

- **Key export and import are refused over TCP**, the export unless you allow it (next item).
  `CMD_EXPORT_PRIVATE_KEY` and `CMD_IMPORT_PRIVATE_KEY` reply `RESP_CODE_DISABLED` (upstream's reply
  without key export), and the app CLI's `get prv.key` and `set prv.key` answer as if compiled out.
  The TCP port has no authentication, as in ZephCore, so by default EmberMesh does not let it reach
  the identity key. Bluetooth and USB are unchanged.
- **`wifi.keyexport`, an opt-in for the key export over TCP.** `get wifi.keyexport` and
  `set wifi.keyexport <0|1>` do not exist in ZephCore, which always exports the key over TCP. With
  it on, `CMD_EXPORT_PRIVATE_KEY` over TCP returns the key, to the TCP client that asked and to
  no other app; everything else refused over TCP stays refused. Default off. It takes effect at
  once. While a changed `wifi.*` setting waits for the reboot, it cannot be turned on
  (`Err - WiFi settings changed, reboot first`), because the node is still on its old network. It can be set on the USB console and in the app's CLI over USB or Bluetooth; over TCP it
  replies `Err - not available over WiFi`, and a remote contact gets `Unknown command`. A remote contact or a TCP
  client that sets `wifi.ssid`, `wifi.pwd` or `wifi.enabled`, or runs `set wifi.clear`, turns it off. It is
  saved as `zc.wifi_kx:1` in `prefs.json`, written only while on, so it adds
  nothing to the file while off. ZephCore ignores the key and drops it on its next save. A file
  without it, or with any value but `1`, reads as off. The risk and its use:
  [companion-wifi.md](companion-wifi.md#apps-that-need-the-private-key).
- **`get wifi.pwd` is refused over TCP.** The app CLI replies `> Err - not available over WiFi`
  instead of the password. Over Bluetooth, and on the USB console, it replies the password as in
  ZephCore. `set wifi.pwd` and the other `wifi.*` commands work over TCP.
- **Secrets asked for over Bluetooth or USB never go to TCP**, whatever `wifi.keyexport`
  says. The private key export, `get prv.key`, `get wifi.pwd`, the Bluetooth PIN in
  `CMD_DEVICE_QUERY`'s reply and the signing replies, answered over Bluetooth or USB, go only to the app that asked, never as a copy to another app (see
  [Companion links](#companion-links)), and never to a TCP client. With the TCP port in the image,
  a v-contact CLI command whose reply would carry the key or the WiFi password replies
  `Err - not available over WiFi`, because the reply becomes a message any app can sync.
- **No signing, PIN change or PIN read over TCP.** `CMD_SIGN_START`, `CMD_SIGN_DATA`,
  `CMD_SIGN_FINISH` and `CMD_SET_DEVICE_PIN` reply `RESP_CODE_DISABLED`; `CMD_DEVICE_QUERY` reports
  the Bluetooth PIN as 0.
- **No factory reset over TCP.** `CMD_FACTORY_RESET` replies `RESP_CODE_DISABLED` and the app CLI's
  `erase` replies `Err - not available over WiFi`: a reset brings back the default Bluetooth PIN and
  erases the bonds. A TCP `CMD_APP_START` also leaves the shared signing state and a held
  v-contact confirmation alone.
- **No power-off and no flashing mode over TCP.** The app CLI's `start dfu`, `poweroff` and `shutdown`
  reply `Err - not available over WiFi, use USB or Bluetooth`, in a message to the v-contact too. After
  them the node stays off, or in its ROM loader, until someone goes to it, and the TCP port has no
  password. ZephCore runs them. `reboot` and `start ota` still work over TCP, because the node comes
  back by itself. USB, Bluetooth, the device's own screen and button, and a remote contact with the
  remote-CLI permission are not affected.
- **No remote powers granted over TCP.** A contact added or updated over TCP never gets the
  remote-CLI permission (an existing contact keeps its stored one), and the app CLI's
  `set find.allow` replies `Err - not available over WiFi`.
- **A remote contact cannot read the WiFi password.** `get wifi.pwd` is not among the commands a
  remote contact with the remote-CLI permission may run (upstream allows it); it gets
  `Unknown command`. This holds on every companion with WiFi.
- **A slow TCP client does not hold up Bluetooth and USB.** Replies that find the TCP queue full
  are dropped for TCP only (the contact dump waits for room instead, so none of it is lost). A stored
  message whose reply would be dropped is not sent to anyone and stays stored: the client gets it
  when it asks again, and the other apps get their one copy then. A request for the next message
  confirms the last one, so it waits, with everything the client sent after it, while the last one is
  not yet in the TCP socket. ZephCore confirms it at once, and the message is lost if the connection
  then ends. A
  queue that stays full, or a send that is stuck, for 10 seconds closes the client. ZephCore
  closes it after 2 seconds, which a few lost WiFi packets can reach.
- **One client at a time, with a keep-alive.** As in ZephCore, a second client is refused while one
  is connected. EmberMesh also sends a keep-alive every 10 seconds and drops a client silent for
  30 seconds. ZephCore has no keep-alive, so a client that vanished can hold its slot there.
  One exception to the refusal: once the client has sent no frame for 30 seconds, a new connection
  from the same IP address replaces it, because a connection that an app forgot still answers
  keep-alives.
- **Small packets.** The companion's WiFi sends no IP packet longer than 576 bytes, so that a long
  contact list gets through a weak link that loses large packets.
- **The image needs PSRAM.** The XIAO ESP32-S3 has it. The companion's state lives there so that
  Bluetooth and WiFi fit in internal RAM together.
- **`set wifi.pwd` echoes as `*` on the USB console** (see the typed-secrets difference under
  [CLI](#cli)).

## Observer

The observer (ESP32-S3 only; setup in [observer.md](observer.md)) is compatible with ZephCore's
observer: the same topics, JSON and credentials file (`/repeater/obs_creds`). A node moves between
the two in place. It is released for the XIAO ESP32-S3 (the RAK3112 one too, marked Untested). Deliberate differences:

1. **The node name is JSON-escaped** in `origin`: `"`, `\`, control bytes, and bytes that are not
   UTF-8 (as `\u00XX`), and the escaped name is cut at 63 bytes, never inside a character or an
   escape. ZephCore 1.19.2 does the same, but copies bytes that are not UTF-8 raw and can cut inside
   a character. Other text is copied raw. A message over 1023 bytes is dropped, never cut.
2. **The banner title is `EmberMesh Observer`**, and its help lists TLS mode 2, `mqtt.ca` and
   `help brokers`.
3. **`set mqtt.tls 2`** is TLS with the broker's certificate checked against a stored CA. Any other
   nonzero value is 1. New: `set mqtt.ca begin|clear` and `get mqtt.ca`. Broker TLS is TLS 1.2 only, with the
   four ECDHE-ECDSA and ECDHE-RSA AES-GCM suites (AES-128 and AES-256): the library is a minimal
   build that keeps these images about 245 KiB smaller. A broker that needs another suite or only
   TLS 1.3 cannot connect, and a certificate chain using P-521 no longer works. Chains signed with
   SHA-1 or RSA-PSS still connect and verify.
   The library also keeps smaller TLS record buffers than its default (8 KiB for what the broker
   sends, 2 KiB for what the node sends, against 16 KiB each), which cuts about 22 KiB of heap from
   each broker session (calculated from the library's buffer formula; the effect on the free heap
   is not yet measured on a node). A broker whose certificate message is over 8 KiB in one TLS
   record cannot connect (`tls: handshake failed` in the log): ordinary public chains are well under
   that, and MQTT traffic is small records. The certificate check and the cipher suites are unchanged.
4. **Typed secrets echo as `*`** (`set wifi.psk`, `set wifi.pwd`, `set mqtt.password`, `set mqttN.password`,
   `password`, `set guest.password`, `set ro.password`, `set prv.key`, also behind a leading `xx|` tag).
   ZephCore echoes them.
5. **`set lat nan` and `set lon nan` are refused** with ZephCore's range text.
6. **Numbers saturate at 32 bits** (`atoi`), and an out-of-range value is refused.
7. **`set mqtt.iata` takes letters and digits only.** ZephCore accepts `/`, `+` and `#`, which
   break the topic.
8. **The MQTT client id is `<name>-<8 key hex digits>`**, so two nodes with one name do not clash.
9. **New topics (after `set mqtt.iata`) and a new client id (after `set name`) apply at the next
   reconnect.**
10. **SNTP may set the clock in either direction**, and does not start the 7-day hold-off of the
    mesh time sync. A failed SNTP query is retried (30 s, doubling to 10 minutes) until one
    succeeds, and again on that schedule while a broker waits for a trusted clock; ZephCore
    queries once.
11. **The self-advert is sent only from a trusted clock** (retained clock or SNTP), and its
    timestamp is capped at the last trusted reading plus the time since. A clock more than two
    years past the firmware build is never trusted. An SNTP answer still sets the clock as
    ZephCore's does, but it becomes the trusted reading only if it is within a day of the
    trusted reading before it (or there was none), or the mesh time sync's consensus agrees
    with it (at least six tenured senders, a strict majority of them): one bad time server cannot date the self-advert or a login token far ahead.
12. **The connect-time status and self-advert are retried every second** if the queue is full.
    Queued packets are sent before the status.
13. **Unreadable credentials are never overwritten with defaults.** The credentials file is
    written only when it changed, the CA file only when the CA changes.
14. **`erase` replies before it formats**, and the node reboots 2 seconds later.
15. **A first boot on a volume without role data is never formatted.**
16. **The reconnect backoff resets only after a session proves itself** (a PINGRESP to the
    session's own PINGREQ, or 60 seconds up), not on CONNACK. A PINGREQ also goes out after
    45 seconds without anything from the broker, even while the node keeps publishing, and an
    unanswered one ends the session: a broker that stops answering is found.
17. **The SNTP request carries a random nonce** that the answer must echo, and the answer must pass
    a plausibility window (March 2026 to 20 years after the build).
18. **`start ota` and `stop ota` open and close a firmware upload page** on the observer's network
    address, with no reboot. They are not in the `help` banner. After an installed update, and
    after a failed boot selection, the observer reboots. See [ota.md](ota.md#observer).
19. **More brokers.** Up to 6 brokers (2 on a board without PSRAM): the main one from the
    credentials file, the others set with `set mqttN.*` (`help brokers` lists them). The main
    broker can also use WebSocket and a login token signed with the node key (`set mqtt.transport`,
    `mqtt.auth`, `mqtt.audience`, `mqtt.path`, and `mqtt.verify`, which is `mqtt.tls 2`). These
    settings live in `/repeater/uplink_brokers`, which ZephCore ignores: after a move back to
    ZephCore the main broker keeps its host, login and plain or TLS connection. A broker file of a
    newer layout than the firmware knows is left alone, never overwritten. `set mqttN.password`
    echoes as `*` and a set password reads back as `***`. `set mqtt0.enable off` turns the main
    broker off while the others run (`on` by default); the switch is kept in that file, so
    ZephCore, which ignores it, uses the main broker again after a move back.
20. **Broker security.** A broker from 1 up that turns to `tls` or `wss` checks the certificate
    (`verify on`) unless `verify off` follows; the main broker keeps ZephCore's TLS byte (1: no
    check). Token login over plain TCP or WebSocket, or over TLS without the check, is allowed,
    but the replies to `auth`, `transport` and `verify` end with
    `; WARN token exposed: use tls or wss with verify on`, and `get mqttN.status` (new) shows the
    state, the queue overruns (`overruns=N`), `verify=off` for TLS without the check and
    `insecure` for an exposed token. A token is valid for an hour, names the broker's host (or
    `audience`), and is signed only from a trusted clock between March 2026 and two years after
    the build.
21. **`get mqtt.status` is `connected` while any broker is up**, not only the main one.
22. **The online status and the will carry the node's key**:
    `{"status":"online","origin_id":"<PUBKEY>"}` and `{"status":"offline","origin_id":"<PUBKEY>"}`
    (64 upper-case hex digits), for every broker. ZephCore sends `{"status":"online"}` and
    `{"status":"offline"}`; the MeshCore broker refuses a message without `origin_id` and drops
    the client.
23. **`get uplink.heap`** (new, read only) shows `> internal=<free> min=<lowest> psram=<free>`
    in bytes, sampled by the network side every 250 ms (`min` is the lowest sample since boot,
    so a shorter dip can be missed), or `> unknown` before it runs. With the PSRAM, the TLS
    sessions and broker buffers live there, so `internal` can stay the same for hours (and from
    one boot to the next) while `psram` moves.
24. **A CA paste takes only certificates.** Lines may end in CR, LF, CRLF or a mix; a CRLF pair
    counts as one line end. ESC, Ctrl-C or the line `abort` aborts. Text outside the
    `BEGIN CERTIFICATE`/`END CERTIFICATE` blocks (a command typed into the paste, say), or a
    line inside one that is not base64, refuses the whole paste and clears the CA.
25. **A lost WiFi link is rejoined after short, then growing pauses** (ZephCore 1.18.3: the
    ESP32 driver reconnects, and the replaced 5-second retry is gone). ZephCore does not specify
    the driver's pauses; EmberMesh's station loop uses 1 second three times, then 2, 4, 8, 16 and
    32 seconds, then 60 seconds, from the loss until an address comes back. A station that never
    had a link keeps ZephCore's 10 seconds after a failed join and 5 seconds without an address.
    The same loop serves the repeater and room server uplink, the WiFi companion and the T-Deck.
    A T-Deck update check that finds the station still joining asks it to rejoin at once, which
    cuts a long pause short and starts the growth over.
26. **No raw packet console line.** ZephCore 1.18.3's observer prints
    `HH:MM:SS - D/M/YYYY U RAW: <hex>` for every reception, but only in a build with
    `CONFIG_ZEPHCORE_PACKET_LOGGING` (`packet_logging.conf`; off in ZephCore's normal builds and
    in the conformance oracle). EmberMesh has no packet-logging build for any role (see the
    repeater's missing `DEAD`, `FLT` and `TWIN` lines), so the observer prints no such line. A
    consumer that reads packets from the console cannot; the MQTT feed carries the same frame in
    `raw`.
27. **Receiver watchdog and temperature recalibration are the radio service's**, as in ZephCore
    1.18.3: the jammed-AGC reset after 10 minutes of silence and 8 frozen noise-floor samples (the
    SX1262; ZephCore 1.19.2 removed it), and the board-temperature recalibration (5 C, read hourly,
    confirmed 15 s later; the SX1262 too, as ZephCore 1.19.2). The observer runs the radio
    maintenance on its deadlines like the other roles.

TRACE packets are published with ZephCore's hash. It matches ZephCore and differs from upstream
MeshCore's.

The observer has no BLE. A backup of an observer node holds the WiFi PSK and the MQTT password in
plaintext, with the private key.

## Repeater and room server uplink

On the ESP32-S3 `repeater_uplink` and `room_server_uplink` images (feature `wifi`; the plain `repeater` and `room_server` images have no uplink), the repeater can publish what it hears to MQTT brokers, as
ZephCore's repeater uplink does: the same `uplink.*` commands and replies, the same credentials
file (`/repeater/obs_creds`, enabled by bit 0 of its reserved byte), topics and JSON. Changes are
saved and apply at the next reboot. The XIAO ESP32-S3 images are released.
Deliberate differences:

1. **The room server has the uplink too.** ZephCore's room server has none. Its status says
   `repeat` `off`.
2. **More brokers**, as on the observer: `set mqttN.*` and `set mqtt.transport`, `mqtt.auth`,
   `mqtt.audience`, `mqtt.path`, `mqtt.verify`, kept in `/repeater/uplink_brokers`, with the
   observer's security rules (item 20 there). On these roles they reply `(reboot to apply)` and
   apply at the next reboot; a login token names the host (or audience) the node booted with.
   `help brokers` (local console only) lists them after the `uplink.*` commands. Packets are
   published to the brokers that are up (ZephCore publishes while its one broker is up), and
   `get uplink.status` says `mqtt=up` while any broker is up.
3. **A failed save is not in the reply.** The reply is `OK - reboot to apply` and the save
   happens after it; a failure is logged. ZephCore saves first and replies `Error: save failed`.
4. **The node name is JSON-escaped** and **the MQTT client id is `<name>-<8 key hex digits>`**,
   as on the observer.
5. **Each broker that comes up gets the node's self-advert** after the status, when the
   credentials file holds a position, the name is not the generated default and the clock is
   trusted. ZephCore's repeater sends only the status.
6. **Login tokens are signed only from a trusted clock**: a `time` typed on the local console,
   GPS, a retained clock or network time, between March 2026 and two years after the build. A
   remote admin's `time` or `clock sync` sets the clock and the admin replay floor (see
   [Security and access](#security-and-access)), but not the time tokens and the self-advert are
   signed with. Network time follows the observer's
   rule (item 11 there): it sets the clock, but moves the signing time by more than a day only
   when the mesh time sync's consensus agrees. The admin replay floor has a rule of its own, also
   on firmware more than two years old:
   - An answer within a day of the floor, or one the mesh time sync's consensus agrees with, moves
     the floor and confirms it.
   - On a node without a trusted clock the first answer makes the floor. The next answer replaces
     it, up or down, until one confirms it. A clock kept over a reboot or a power-off is not
     confirmed either (it stood still while the node was off), so the first answer replaces it.
   - An answer more than a day from a confirmed floor does not move it. If the next answer is
     within a day of that one, the two lower the floor if they are behind it. They never raise it:
     the mesh or an admin's `time` does.

   After an answer that settles nothing the node asks again (30 s, doubling to 10 minutes). It
   stops when two answers in a row agree, or after 8 answers, and goes on at the next address
   lease. So one wrong answer cannot lock the admins out, or leave the floor too low, for long.
   Network time also holds off the mesh time sync, as in ZephCore; on the room server it may step
   the clock back. A failed SNTP query is retried as on the observer.
7. **A remote admin cannot redirect a login token.** Over the mesh, `set mqttN.audience`,
   `auth`, `transport` and `verify off` (and the main broker's `mqtt.*` equivalents) reply
   `ERR local console only`. So does ZephCore's `set uplink.mqtt.tls` when it would lower the
   main broker's protection: while the broker checks its certificate (`mqtt.tls 2`, which the
   command's 0 or 1 would turn off), or `0` while it logs in with a token over TLS. ZephCore
   takes both. A remote change of a broker's host (`set mqttN.host`, or ZephCore's
   `set uplink.mqtt.host`, whose reply is unchanged) clears that broker's audience, so the next
   token names the new host. ZephCore's other `uplink.*` commands stay open to a remote admin.
8. **A CA certificate**: `set mqtt.ca begin` on the local console takes a pasted PEM up to an
   empty line (`set mqtt.ca clear`, `get mqtt.ca`), as on the observer (item 24 there: line ends,
   abort, certificates only), and `set mqtt.verify on` (local console) turns on the main broker's
   certificate check (`mqtt.tls 2`). ZephCore's `uplink.mqtt.tls` still takes only 0 or 1. Both
   apply at the next reboot. While a paste runs, a CRLF pair ends a line once: ZephCore's console
   rule (a terminator right after a pair is another pair's tail) would swallow the lone CR that
   closes a paste typed with CRLF lines. Outside a paste the console keeps ZephCore's rule.
9. **Values are stored as the bytes received.** `set uplink.wifi.ssid` and the others store the
   value byte for byte, as ZephCore does (a WiFi name need not be UTF-8); `get` shows a value up
   to its first byte that is not UTF-8, where ZephCore prints it raw.
10. **The credentials file is written only when it changed**, and the broker file only when a
    byte of it changed.
11. **The online status and the will carry `origin_id`, `get uplink.heap` is new, and a silent
    broker is pinged**, as on the observer (items 16, 22 and 23 there). ZephCore answers
    `get uplink.heap` with `unknown config: uplink.heap`.
12. **Typed secrets echo as `*`** on the USB console: the value after `set uplink.wifi.psk `,
    `set uplink.mqtt.password `, `set mqtt.password `, `set mqttN.password `, `password `,
    `set guest.password `, `set ro.password ` and `set prv.key `, also behind a leading `xx|` tag. ZephCore's
    console echoes every character. The replies are unchanged.
13. **`set mqtt0.enable off`** turns the main broker off while the other brokers run, as on the
    observer (item 19 there). ZephCore's `uplink.enable` still turns the whole uplink on or off;
    the main broker's switch lives in `/repeater/uplink_brokers`, which ZephCore ignores, so after
    a move back to ZephCore the main broker is used again.

## Repeater bridges

Setup, wiring and commands: [bridges.md](bridges.md).

ZephCore has no bridges; MeshCore's repeater has an RS232 and an ESP-NOW bridge. EmberMesh follows
MeshCore's frames, settings and `bridge.*` replies, in separate repeater bridge images, with these
differences:

1. **Images without a bridge answer as ZephCore**: `get bridge.type` replies `??: bridge.type`
   and `set bridge.delay 5` replies `unknown config: bridge.delay 5`. MeshCore without a bridge
   answers `get bridge.type` with `> none`.
2. **An empty ESP-NOW secret means no XOR.** `set bridge.secret ` (nothing after the space) is
   accepted, as in MeshCore, where the next ESP-NOW packet then divides by zero and crashes the
   node.
3. **A packet over 246 bytes is not sent over ESP-NOW.** It is dropped; MeshCore writes it past
   the end of its 246-byte buffer.
4. **Injection is limited.** ESP-NOW is open to anyone in WiFi range who knows the secret, and
   the default secret is public, so a flood over the bridge must not starve the radio and the
   node's own traffic. MeshCore injects everything that parses, into the last free packet.
   EmberMesh drops a packet from the bridge (counted, and not remembered, so it can come in
   again later):
   - while fewer than half of the mesh's packet pool is free (16 of 32), whatever
     `bridge.delay` holds back;
   - over 8 packets a second, after a burst of 8 (a token bucket; duplicates and packets that do
     not parse take no token). Real mesh traffic stays far below this; a busier bridge loses
     packets that MeshCore would pass.
5. **The secret ends at its first NUL byte**, as MeshCore's `strlen` reads it: a secret in
   `prefs.json` with an escaped NUL (`\u0000`) is cut there. `set bridge.secret` keeps the first
   15 bytes, as MeshCore, and clears the rest of the field (MeshCore leaves the old bytes after
   the terminator); `get bridge.secret` shows it up to the last whole UTF-8 character.
6. **The RAK3112's RS232 bridge is on GPIO43 (TX) and GPIO44 (RX)**, the WisBlock UART.
   MeshCore's `RAK_3112_repeater_bridge_rs232` puts it on GPIO6 (TX) and GPIO5 (RX), which are
   the LoRa SPI's MOSI and SCK on that board.
7. **Injected packets are checked as packets heard over LoRa are.** A packet from the bridge
   with a payload version above 1 is dropped, as the radio receive path drops it; MeshCore's
   bridges pass it to the mesh. A packet without payload bytes is dropped, as in MeshCore's
   bridges (the radio path accepts one).
8. **The ESP-NOW bridge warns about the default secret.** When it starts with MeshCore's public
   default `LVSITANOS`, the boot console prints `WARNING: the ESP-NOW bridge uses the default
   secret; change it with: set bridge.secret <new>`. The bridge still starts (MeshCore's default,
   `bridge.enabled` on, is kept). Set a secret of your own on every node of the bridge: the XOR
   only keeps bridges apart, it is not encryption, and anyone with the secret can inject
   packets.
9. **A `bridge.baud` between the nRF52840's standard rates is rounded up to the next one**
   (100000 runs at 115200), as in MeshCore's nRF52 builds; on the ESP32-S3 the UART runs the
   rate as given, as in MeshCore's ESP32 builds. Use a standard rate (9600, 19200, 38400, 57600,
   115200) between an nRF52 and an ESP32-S3 node.
10. **The power-save veto has no effect yet.** MeshCore keeps a node with a running bridge out of
    power-save sleep. EmberMesh has the same rule (the repeater's `bridge_keeps_awake`), but no
    EmberMesh bridge image sleeps between radio events (the light-sleep images have no bridge), so nothing asks it.
11. **Turning the ESP-NOW bridge on at run time can cost a LoRa packet.** At boot the bridge
    starts before the LoRa radio, but `set bridge.enabled on` (or a settings change after the
    radio refused a channel) starts the WiFi while the radio runs; the first WiFi start masks
    interrupts for up to about 60 ms, and a packet arriving then can be missed.
12. **A channel the WiFi radio refuses leaves the bridge stopped.** MeshCore's CLI accepts
    `bridge.channel` 1 to 14, but channel 14 is not allowed in the radio's default country;
    the bridge then logs it and stays stopped until the next `bridge.*` change, as MeshCore's
    `begin()` gives up. (Item 5 covers how a secret with a NUL or non-UTF-8 bytes is cut and
    shown.)

## Boards

- **RAK3401 + RAK13302 1 W**: GPS, WisBlock sensors and a display
  are not wired. System OFF draws about 249 uA, where ZephCore leaves the PA rails on (about
  9.7 mA).
- **Seeed T1000-E** (nRF52840, Semtech LR1110 radio, Airoha AG3335 GPS, no screen): released, tested
  on hardware (companion; the repeater has no separate report, and a GPS position fix and a soak
  are not confirmed). Board name `seeed-t1000e` (alias
  `t1000e`). Differences from MeshCore and ZephCore:
  - **7.8 kHz bandwidth.** Refused: see [7.8 kHz on an LR1110](#78-khz-on-an-lr1110).
  - **No RX duty cycle.** The LR1110 driver has none, so the receiver stays on.
  - **GPS sleep.** The GPS UART is receive-only, so the GPS gets no backup-sleep command. It is
    switched off by cutting its power rail.
  - **Unused hardware.** The buzzer, accelerometer, light sensor and temperature sensor are not
    used.
  - **Battery.** The generic battery curve is used, not one measured for this board.
  - **LR1110 firmware.** The radio's own firmware below `0x0303` cannot use the MeshCore sync word.
    ZephCore ships an updater for it; EmberMesh does not.
  - **Bootloader.** The bootloader may not read the button (it expects the opposite polarity). Use
    the 1200-baud touch or `start dfu` ([flashing.md](flashing.md#seeed-t1000-e)).
  - **Coming from Meshtastic.** Flash the board's wipe image once before the first node image
    (see [Storage and files](#storage-and-files)).
- **RAK4631 WisBlock core** (nRF52840 and SX1262): released, tested on hardware (repeater). ZephCore releases it as companion and repeater only; EmberMesh
  builds all five roles. The RAK1910 GPS and an OLED display are not supported yet. The TCXO runs
  at 3.3 V, as ZephCore does (MeshCore uses a lower voltage). The stock RAK bootloader reports the
  same identity as a RAK3401, so only the board name and `--serial` tell them apart. The firmware
  never writes UICR `NFCPINS`; the user button on P0.09 works only when the NFC pins are already
  GPIOs. Environment
  sensors (feature `env-sensors`, RAK4631 and Wio Tracker L1 images only), a RAK1901 (SHTC3) and a RAK1906 (BME680),
  are only partly tested on hardware: the repeater's BME680 reports voltage, temperature, humidity, pressure and gas resistance; the RAK1901 has not been tried. Telemetry follows ZephCore: only for requesters with the
  environment permission; channels 2, 3... in probe order SHTC3, then BME680 (a sensor missing at
  boot takes no channel; one whose read fails keeps its channel and reports nothing). SHTC3:
  temperature and humidity. BME680: temperature, humidity, pressure and altitude (from pressure).
  There is no Bosch BSEC, so no IAQ score. Differences from ZephCore:
  - **Gas resistance.** The BME680 also reports gas resistance in ohms, as an LPP generic-sensor
    record. MeshCore's plain path has it; ZephCore does not. EmberMesh adds it only when the gas
    reading is valid and the heater stable.
  - **Cached readings.** The sensors are read every 60 s and a reading is reported for up to 180 s
    after it was taken. ZephCore reads the sensor on every query.
  - **BME680 address.** Probed at 0x76, then 0x77. ZephCore probes 0x76 only.
  - **Only two sensors.** Only the SHTC3 and the BME680 are driven. ZephCore also probes the
    LPS22HB (RAK1902) and other parts (AHT20, SHT4x, SHT3x) that would take channels before the
    BME680, so channel numbers can differ on a node that has such a sensor.
  - **Compensation.** The BME680 values are computed with Bosch's BME68x Sensor API (BSD-3), not
    Zephyr's `bme680` driver, so numbers can differ slightly. One deliberate change: the pressure
    `par_p10` term is computed in 64 bits, because Bosch's 32-bit code overflows above about
    1065 hPa.
- **Heltec Mesh Node T096** (nRF52840, SX1262 behind a KCT8103L PA/LNA). ZephCore releases it as
  companion and repeater only; EmberMesh releases all five roles. Transmit power as ZephCore and MeshCore: 9 dBm
  for a new node, `set tx` capped at 22 dBm. Differences from ZephCore's board:
  - **FEM enable.** The front end's chip enable (CSD, P0.12) stays high while the node runs;
    ZephCore drops it while the radio sleeps. The receive path select (CTX, P1.09) follows
    ZephCore's `lna-bypass-gpios`: high while transmitting, and otherwise low with
    `radio.fem.rxgain on` (receive through the LNA, the default) or high with `off` (LNA
    bypassed). The chip enable is never the knob.
  - **Rails in System OFF.** The front end's rail (P0.30), its enable and the TFT and peripheral
    rail (P0.26) are switched off for System OFF; ZephCore leaves them on.
  - **UI.** The T1's pages without the Buzzer page. One button: one tap the next page, two the
    previous page, three the LEDs, four the GPS, five a flood advert, as ZephCore's T096.
  - **I2C header not wired.** ZephCore enables the header's I2C bus (P0.07 SDA, P0.08 SCL) and
    probes its usual environment sensors there; EmberMesh does not drive it yet, so sensors on it
    report nothing. The unidentified SPI flash footprint is unused, as in ZephCore.
- **Seeed SenseCAP Solar Node P1** (nRF52840 and SX1262 on a XIAO core, L76KB GPS, 2 MB QSPI
  flash, no screen): untested on hardware, released and marked Untested. Board name
  `seeed-sensecap-solar` (alias `solar-p1`); all five roles. Contacts and channels on the QSPI
  `/ext` volume, as in ZephCore. Differences from ZephCore and MeshCore:
  - **Battery multiplier.** MeshCore's (3.0, so `raw * 10800 / 4096`), not ZephCore's 10854. ZephCore's
    board battery curve is not used, only its top point (4200 mV) as the full voltage.
  - **Heartbeat LED.** The white LED blinks at full brightness; ZephCore dims it to 10 % with PWM.
  - **Grove I2C not used.** The port is on the NFC pins, which ZephCore frees by writing the UICR.
    EmberMesh never writes the UICR, so no environment sensor is read.
  - **Bootloader.** It reports the XIAO nRF52840's identity, so the tools cannot tell the two
    apart: check the board name and `--serial`
    ([flashing.md](flashing.md#seeed-sensecap-solar-node-p1-and-heltec-t114-untested)).
  - **GNSS reset.** P1.03 is left undriven, as in MeshCore and Meshtastic. Only ZephCore drives it
    (active high, held released), and the polarity is unconfirmed.
  - **Second button.** P1.07 (aux / touch) is not used.
- **Heltec Mesh Node T114** (nRF52840 and SX1262, GPS, ST7789 TFT): untested on hardware,
  released and marked Untested. Board name `heltec-t114` (alias `t114`); all five roles.
  Differences from ZephCore and MeshCore:
  - **Headless.** No image drives the TFT; its supply and backlight are held off, as in ZephCore's
    `no_display` build. ZephCore's default T114 build has a screen UI; EmberMesh has none yet.
  - **Battery multiplier.** MeshCore's (4.9, so `raw * 17640 / 4096`), not ZephCore's 17728.
  - **I2C header not wired.** Its supply (VEXT) is the GPS rail, which the GPS duty cycle switches
    off, so no environment sensor is read. ZephCore probes sensors there.
  - **P1.05.** MeshCore drives it high as a radio power enable; it is the GPS's serial line into
    the MCU, so EmberMesh (as ZephCore) does not.
  - **Unused hardware.** The QSPI flash (as in ZephCore) and the WS2812 LEDs are not used.
- **Seeed Wio Tracker L1** (nRF52840 and SX1262, L76KB GPS, 2 MB QSPI flash, SH1106 OLED):
  untested on hardware, released and marked Untested. Board name `seeed-wio-tracker-l1` (alias
  `wio-l1`); all five roles; the L1 Pro is the same board. ZephCore releases it as companion and
  repeater only. The Wio Tracker L1 1W is a different product and is not supported. Differences from
  ZephCore and MeshCore:
  - **Headless.** The OLED is not driven and the joystick is not used; the buzzer is held silent.
    The OLED may keep an old picture after a reflash until a power cycle.
  - **Battery multiplier.** ZephCore's 7236; MeshCore's works out to 7200. Only the top point of
    ZephCore's battery curve (4190 mV) is used.
  - **LED.** The one LED is the heartbeat and there is no radio LED, as in ZephCore; MeshCore
    blinks it on transmit.
  - **GPS standby.** There is no supply switch: P1.09 is the module's WAKEUP line. Off and between
    fixes the module is in standby, still powered, as in ZephCore.
  - **Grove sensors.** An SHTC3 or a BME680 on the Grove port is read; ZephCore probes more types.
- **RAK WisMesh Tag** (nRF52840 and SX1262, AT6558R GPS, no screen): untested on hardware,
  released and marked Untested. Board name `rak-wismesh-tag` (alias `wismesh-tag`); all five roles.
  ZephCore releases it as companion and repeater only. Differences from ZephCore and MeshCore:
  - **Board power enable.** P0.12 is held high, as in ZephCore. MeshCore also names it a second
    button and never drives it.
  - **Battery.** ZephCore's measured multiplier 5973, not MeshCore's computed 6161. Only the top
    point of ZephCore's battery curve (4160 mV) is used.
  - **Accelerometer.** The LIS2DH is not used. The 3V3 rail that feeds it is switched with the GPS.
  - **Bootloader.** The board id `WisMesh-Tag` is accepted for this board only; a RAK4631 board id,
    which a factory Tag reports, is accepted with a warning
    ([flashing.md](flashing.md#seeed-wio-tracker-l1-and-rak-wismesh-tag-untested)).
- **Elecrow ThinkNode M3** (nRF52840, Semtech LR1110 radio, NMEA GPS, no screen): untested on
  hardware, released and marked Untested. Board name `elecrow-thinknode-m3` (alias `m3`); all five
  roles. Differences from ZephCore and MeshCore:
  - **TCXO 3.3 V.** MeshCore, Meshtastic and ZephCore's comments say 3.3 V; ZephCore's devicetree
    value is 1.8 V.
  - **Power-off levels.** The LED supply (P0.29), the GPS supply (P0.14) and the EEPROM supply
    (P0.07) are switched off, with the LEDs, the GPS standby and TX lines and the buzzer lines.
    ZephCore sets those three high at boot and declares nothing that switches them off. P0.16 and
    P0.17 stay high, as in ZephCore and MeshCore.
  - **Buzzer.** Held off, with both of its enables.
  - **Sensors and clock.** The PCF8563 RTC and the temperature-humidity sensor are not read, and
    the sensor and accelerometer supplies stay off. ZephCore reads the clock and probes sensors.
  - **LEDs.** The green LED is the heartbeat and there is no radio LED, as in ZephCore; MeshCore
    blinks the blue one on transmit.
  - **GPS.** P0.21 is the standby line: off and between fixes the module stays powered. The reset
    line (P0.25) is never configured, as in ZephCore.
  - **Battery.** ZephCore's multiplier 7236 and the generic battery curve.
  - **7.8 kHz bandwidth.** Refused: see [7.8 kHz on an LR1110](#78-khz-on-an-lr1110).
  - **No RX duty cycle.** The LR1110 driver has none, so the receiver stays on.
  - **LR1110 firmware.** Below `0x0303` the radio cannot use the MeshCore sync word. EmberMesh does
    not update it.
- **Elecrow ThinkNode M1** (nRF52840, SX1262, 200x200 e-paper, GPS, buzzer, 2 MB flash): untested
  on hardware, released and marked Untested. Board name `elecrow-thinknode-m1` (alias `m1`); all
  five roles. It behaves as the LilyGo T-Echo below. Other differences from ZephCore and MeshCore:
  - **Buttons.** The page button (P1.10) is the T-Echo's user button: one tap is the next page,
    more taps and holds act as on the T-Echo. The function button (P1.07) is the light key, as the
    T-Echo's touch pad, and wakes the board from power-off. In ZephCore the function button is
    "enter" and two taps on the page button go back.
  - **GPS on hardware V1.0 only.** V2.0 has another receiver (an AG3352) whose reset works the
    other way round, so it stays in reset and the node runs without a GPS. The GPS switch is not
    read.
  - **GPS off.** Off and between fixes the receiver gets its standby line (P1.02). ZephCore also
    holds it in reset (P1.05 low) then, because the receiver may ignore standby. EmberMesh leaves
    P1.05 high, so the GPS may keep drawing current while it is off, and in power-off.
  - **Buzzer.** The T1's melodies and find-me alarm on P0.06. The Buzzer page is there, so the
    companion UI has 14 pages.
  - **Msg wake.** As on the T-Echo, with the function button as the light key.
  - **TCXO 1.8 V**, as in ZephCore and MeshCore; Meshtastic uses 3.3 V.
  - **Clock chip and sensors.** The PCF8563 is not read, and no I2C sensors are probed.
- **LilyGo T-Echo Lite** (nRF52840, SX1262, 192x176 e-paper, optional GPS module): untested on
  hardware, released and marked Untested. Board name `lilygo-techo-lite` (alias `techo-lite`); all
  five roles. ZephCore does not have this board. The screen follows the T-Echo's rules below, but
  for these points. Differences from MeshCore:
  - **Partial refresh.** LilyGo's README says the panel has no fast refresh and advises full ones
    only. EmberMesh uses partial refreshes, as MeshCore and Meshtastic do and the panel's
    datasheet allows, with a full one after 16.
  - **One button.** One tap is the next page, two the previous one, three toggle the LEDs, as on
    the Heltec T096. There is no front light: a press only keeps the screen's controller awake for
    10 s, so page turns stay partial refreshes.
  - **Msg wake.** With `screen.wake` off, a message does not redraw the screen, except in the 10 s
    after a press. It shows at the next redraw, for example after a button press. There is no
    light, so "Msg light" has no use here.
  - **GPS.** For the plug-in L76K module. Off and between fixes its supply is cut.
  - **Flash not used.** Contacts and channels are in the chip's own flash.
  - **Power-off** cuts the 3.3 V supply of the radio, the screen and the flash, as MeshCore does,
    after it drives the pins into them low.
  - **TCXO 3.0 V**, as in MeshCore and LilyGo's examples; Meshtastic uses 1.8 V.
  - **I2C** is not used.
- **Heltec T1**: wake from power-off with the bottom button (ZephCore's top button is read by the
  bootloader as "enter DFU"). The companion UI has 14 pages (no WiFi page; one more, Msg wake),
  shows the BLE PIN full-screen only while pairing, wakes the screen on a new message, shows UTC,
  and has no vibrate mode. The Msg wake page or `set screen.wake off` stops a message from turning
  the screen on (the stored `zc.wake` pref, on by default; the same on the T096). A screen that is
  already lit goes dark at its normal time (a message does not extend it), and the buzzer and the
  LED act as before. A first long press on the Advert page sends zero-hop, and a second within 3 s also floods.
- **LilyGo T-Echo**: the e-paper redraws only for a reason, never on a timer: an incoming message,
  a button press, a page change, a GPS fix, a BLE pairing PIN, or a battery change of 10
  percentage points or more since the last redraw. The clock and uptime show the time of the last
  redraw and catch up at the next one. The full refresh that clears ghosts runs with a redraw once
  16 partial refreshes have piled up and the buttons have been quiet for 5 s. While the front light is off, the e-paper controller is in deep sleep (as in ZephCore; the picture stays). The first redraw after it is a full refresh (a flash of about 1.5 s) instead of a partial one, because the controller is reset and its base image is not trusted; redraws while the light is on stay partial. The front light is
  manual: touching the pad lights it for 10 s; boot and incoming messages do not. A long press
  (1 s) on the pad toggles "light on incoming message" (off by default, shown as "Msg light:
  on/off", kept across reboots; while on, `prefs.json` has `zc.msg_lt:1`, which stock ZephCore ignores (it keeps your other settings, and the toggle is off after a downgrade). This toggle does
  not change the redraw: a message redraws the screen with it on or off.

  The Msg wake page or `set screen.wake off` stops that (the stored `zc.wake` pref, on by
  default). Then, while the front light is off, a message does not redraw the screen and does not
  light it, even with "Msg light" on. The screen shows the new unread count at its next redraw, for
  example after a button press or a touch of the pad. While the light is on, a message redraws the
  screen but does not extend the light's time. The buzzer and the LED act as before. The companion UI
  has 13 pages, with Msg wake and no buzzer page. Wake from power-off by touching the pad, pressing
  reset or plugging in USB. GPS standby is a full power-off.
- **Battery readout on USB (T1, T-Echo, ThinkNode M1, T-Echo Lite)**: while USB power is present the screen shows "USB" in place of the battery percentage and voltage, because the battery sense then reads the charger rail. The CLI and the companion protocol report the measured value as before. No board exposes a charge-status pin, so there is no "Charging".
- **XIAO nRF54L15**: flashed over SWD, no UF2. Uses all 256 KiB of RAM. The bond store is a raw
  area at `0x14A000`; ZephCore's `/lfs/settings` is left alone. Boot after `reboot`, a panic or a
  probe reset is about 3 s slower. Release companions use BLE only; the cable companion is in
  `-dev` images.
- **XIAO nRF52840**: contacts and channels on the QSPI `/ext` volume, as in ZephCore.
- **XIAO ESP32-S3 and RAK3112 (ESP32-S3)**:
  - *USB.* Every role uses the chip's USB-Serial-JTAG port, not a native USB CDC port as the
    ZephCore companion does. The host sees Espressif's name, "USB JTAG/serial debug unit", with the
    board's MAC as the serial, not an "EmberMesh ..." string. `espflash` can reset the board into
    its bootloader by itself. With no program reading the port, output is dropped.
  - *Power saving.* The repeater, room server and sensor images of both boards have automatic light
    sleep (see [Light sleep](#esp32-s3-light-sleep)); on every other ESP32-S3 image the CPU idles between
    events, `powersaving on` is stored and replies `on - Immediate effect`, and `get pm` replies
    `Error: no light sleep on this build`. `poweroff` is deep sleep. The XIAO wakes on its user
    button. The RAK3112 has no button: wake it with EN/RESET or a power cycle.
  - *Download mode.* `start dfu` reboots into the ROM download mode and stays there until EN/RESET,
    a power cycle, or an xtask flash or reset.
  - *Battery.* The XIAO has no battery divider, so the battery reads 0, as in ZephCore and upstream.
    The RAK3112 reads no battery either. The LilyGo T-Deck reads its battery (the divider on GPIO4)
    at boot, then every 2 s with the screen on and every 30 s with it off: the ADC that the random
    number generator uses as its entropy source is borrowed for about 0.2 ms per reading and checked
    when it is handed back. Random numbers are drawn again only after the generator has run
    undisturbed for at least 1 ms. If the ADC ever does not come back exactly as it was, the node
    resets (an entropy fault, as for any failed check of the random number generator) and leaves the
    battery reading off until the next power-on reset: the power switch, a battery or USB connected
    to a board without power, or the reset button. The firmware's own power-off (`poweroff`, the
    low-battery power-off) is a deep sleep, and waking from it keeps the battery reading off.
    Upstream MeshCore reads the same pin with a fixed 3.3 V scale; EmberMesh uses the chip's eFuse
    ADC calibration, so the two can differ by a few percent. The T-Deck has no charge-status line,
    so the screen never shows charging.
  - *BLE address.* The identity address is derived from the chip's MAC and differs from the one
    ZephCore uses, so re-pair the phone (this adds to the bond change above).
  - *RAK3112 images* are released, marked Untested (little hardware testing). Both boards have an
    observer image (about 1.0 MB) and the `_uplink` repeater and room-server images.
- **Heltec WiFi LoRa 32 V3, V4 and V4-R8** (ESP32-S3, SX1262): released, marked Untested.
  Six images each (companion, repeater, room server, sensor, KISS modem, observer). They are
  headless, with no light sleep, uplink or bridge images. The V3 and V4 companions have BLE only; the
  V4-R8 companion has the companion's WiFi. The V3 has no PSRAM, so its observer runs on the
  internal heap. Differences from ZephCore's boards and MeshCore's variants:
  - **Transmit power on the V4 and V4-R8.** A new node starts at 10 dBm (MeshCore's
    `LORA_TX_POWER`); ZephCore starts at 12. `set tx` stops at 22 dBm, about 28 dBm out of the
    front end, as MeshCore's `MAX_LORA_TX_POWER`. The V3 has no front end: a new node starts at
    ZephCore's 22 dBm default, and 22 is the cap.
  - **Battery voltage.** The reading uses MeshCore's formula: multiplier 5.42 on the V3 and V4,
    5.0715 on the V4-R8, from the 10-bit value of eight samples. ZephCore scales the calibrated
    ADC reading by 5720 (V3, V4) and 5390 (V4-R8), so the two report different millivolts for the
    same battery. The reading is taken at boot and every 30 s, and a value under 1000 mV is no
    battery. The V4-R8 has no divider switch (GPIO37 is a PSRAM pad there and is never touched).
  - **Battery switch polarity (V3).** The V3 reads GPIO37 once at boot to learn which level
    switches the divider on, as MeshCore's V3 does. ZephCore fixes it active high. The V4 is active
    high as in ZephCore.
  - **Settle delay.** The divider is switched on 50 ms before the first conversion. MeshCore's V3
    reads at once. The 50 ms is not measured on a board.
  - **Random numbers.** The battery reading borrows ADC1, which is the entropy source, for under a
    millisecond per reading and checks it on return, as on the T-Deck (see above). A failed return
    resets the node and leaves the battery reading off until the next power-on reset.
  - **Vext and display.** Vext (GPIO36; GPIO40 on the V4-R8) is never switched on, and the OLED
    and TFT are not driven. ZephCore's V3 keeps Vext on for the OLED. There is no GPS: ZephCore's V3
    reads an external GPS on UART1, which EmberMesh does not.
  - **One V4 image.** The V4 image reads the front-end module at boot (GPIO2 after the module's
    supply has been on for 1 ms) and drives a GC1109 (V4.2) or a KCT8103L (V4.3). ZephCore has a
    separate board for each and does not probe. MeshCore probes as EmberMesh does. The manufacturer
    name is `Heltec V4` on both; ZephCore reports `Heltec V4.3` for a V4.3. The V4-R8 always drives the
    KCT8103L and only logs the probe. `radio.fem.rxgain` works on the KCT8103L and answers unsupported
    on the GC1109.
  - **Radio reset.** NRESET (GPIO12) is a push-pull output; ZephCore configures it open-drain on
    all three boards. MeshCore's V3 leaves reset unconnected, as its variant sets `RADIOLIB_NC`; EmberMesh
    drives GPIO12 on the V3 as ZephCore does.
  - **Wrong-board halt (EmberMesh only).** At boot the image reads the chip's PSRAM from eFuse
    before it takes a pin, and halts if this image would drive the chip's PSRAM bus (a V3 or V4
    image on a V4-R8) or set up an octal PSRAM that is not there (a V4-R8 image on another chip).
    A V3 image on a V4, or the reverse, boots with a warning. The halt message goes to the
    USB-Serial-JTAG port and to UART0 at 115200 baud, which a V3 shows on its USB port. It repeats
    every 5 s. `cargo xtask` runs the same eFuse check before it
    flashes or backs up.
  - **V3 wired link.** The V3's USB port is a CP2102 on UART0 at 115200 baud, as in ZephCore, not
    the chip's USB-Serial-JTAG port. `cargo xtask` needs `--port` for it (see
    [flashing.md](flashing.md#heltec-wifi-lora-32-v3-heltec-v3-cp2102-port)).
  - **V3 flash layout.** The V3 has its own 8 MB partition table (`fw-esp/partitions/heltec_v3.csv`),
    with the bond store at `0x79C000` and `/lfs` at `0x7A0000`, where ZephCore's V3 keeps its
    settings partition and `/lfs` (its `partitions.overlay`), and `ota_0` at ZephCore's slot0
    (`0x10000`). A node moved in place from ZephCore keeps `/lfs` (identity, prefs, contacts), as on
    the XIAO ESP32-S3. The offsets are checked against ZephCore's V3 overlay by the host tests; the
    round trip has not been run on a V3. The XIAO's table is not the V3's: `cargo xtask` refuses a
    V3 image on a XIAO node (the XIAO's table and image) and a XIAO image on a V3 node (by the V3
    image's board marker), besides the eFuse PSRAM check. The V4 and V4-R8 use ZephCore's 16 MB
    offsets (bond store `0xF9C000`, `/lfs` `0xFA0000`), as the RAK3112 does.
  - **No companion WiFi on the V3 and V4.** ZephCore's V3 companion has WiFi (with 110 contacts).
  - **No light sleep.** The CPU idles between events; `get pm` replies
    `Error: no light sleep on this build`. ZephCore holds the radio's lines across light sleep on
    these boards.
- **LilyGo T-Beam 1W** (ESP32-S3-WROOM-1 N16R8, SX1262 behind a 1 W PA, a PA fan and thermistor):
  released, tested on hardware (companion; the repeater, room server, sensor, KISS modem, observer
  and uplink images, running from a battery and the fan under a long, hot transmission are not
  confirmed). It has the RAK3112's image set: the companion (BLE and the companion's
  WiFi), repeater, room server, sensor, KISS modem, observer, the two `_uplink` images and the two
  bridge images, on the RAK3112's 16 MB partition table. Headless: the OLED and the GPS are not
  driven. Compared with upstream MeshCore's T-Beam 1W variant:
  - **Transmit power.** As MeshCore: `set tx` stops at 22 dBm, about 32 dBm out of the PA. A new
    node starts at 10 dBm, as on the Heltec V4.
  - **Radio power and LNA.** As MeshCore: the radio's supply (GPIO40) comes up 10 ms before the
    radio is touched and goes off at power-off; the LNA line (GPIO21) is high only while receiving.
    The TCXO is driven at MeshCore's 3.0 V; Meshtastic uses 1.8 V on this board, and the module's
    datasheet does not say. A T-Beam 1W runs as a companion on 3.0 V.
  - **Fan while transmitting.** MeshCore's `auto` mode runs the fan during every transmission and
    for 15 s after it. EmberMesh runs it for a transmission only when the PA thermistor reads
    `fan.lo` or more (or has no plausible reading), then for the same 15 s; a cool PA stays quiet.
    Outside a transmission both follow the thermistor: on at `fan.hi`, off below `fan.lo`, on when
    the reading is implausible (below -20 °C, above 120 °C, or a failed conversion), and a
    transmission never latches the thermal state. The commands and replies are MeshCore's
    (`get fan`, `set fan on|off|auto`, `set fan.lo`, `set fan.hi`, with no getters for the last two; see [CLI](cli.md)). The fan runs
    at boot until the first reading, about a second.
  - **Fan safety floor.** MeshCore has none: `set fan off` or a high `fan.hi` keeps the fan off at
    any temperature. EmberMesh runs the fan in every mode (`off` too) and whatever `fan.lo` and
    `fan.hi` say once the PCB next to the PA reads 65 °C, and lets go below 60 °C. The two limits
    are fixed in the firmware. `get fan` is unchanged: it shows the reading and `fan=on`. It never
    stops a transmission. A missing reading does not trigger it, so `off` with no reading keeps the
    fan off, as MeshCore does; `auto` runs the fan then.
  - **Stuck thermistor reading.** A reading whose eight raw conversions are identical, three
    readings in a row with the same code, counts as no reading (the fan runs in `auto`): a real
    converter has noise, a pad on a test bus or a stuck converter has none.
  - **Fan settings.** EmberMesh keeps them in `prefs.json`, in the `zc` object (`fan`, `fan_lo`,
    `fan_hi`), and writes the keys only when they differ from the defaults (`auto`, 30, 36), so a
    default node's file is unchanged. MeshCore keeps them in its own settings store, so a node moved
    from MeshCore starts at the defaults.
  - **Thermistor reading.** GPIO14 is on ADC2. EmberMesh borrows ADC2 from the entropy source for
    each reading (eight conversions with the eFuse calibration, under a millisecond, once a second)
    and checks it on return, as the battery reading does with ADC1; a failed return resets the
    node. The reading claims ADC2 from the WiFi radio for that time; MeshCore reads through
    Arduino's arbiter and treats a refused conversion as no reading.
  - **Battery.** As MeshCore: GPIO4 with a ×3 divider, MeshCore's 12-bit formula, a 2S pack. The
    node reports millivolts (about 6000 to 8400); the phone app turns them into a percentage, as it
    does for MeshCore. The reading cannot be calibrated yet (see `set adc.multiplier` under
    [CLI](#cli)).
  - **Light sleep.** The repeater, room server and sensor have it (see
    [ESP32-S3 light sleep](#esp32-s3-light-sleep)). The fan task wakes the chip about once a second
    to read the thermistor. MeshCore's variant has no light sleep.
  - **Wrong-board refusal (EmberMesh only).** The images carry the `embermesh-tbeam1w-` marker (the
    uplink and bridge images carry the plain role's name after it), and the image halts at boot on
    a chip without octal PSRAM, as on the Heltec V4-R8.
  - **PA drive.** ZephCore's measured-optimal PA table (paDutyCycle, hpMax and the power byte
    changing together at each dBm) was tuned for a bare SX1262 into 50 ohm. Behind the 1 W PA it
    gave an uneven output (on the bench, 2, 6, 10 and 14 dBm were heard at -24, -31, -24 and
    -11 dBm). The T-Beam 1W uses RadioLib's classic setting instead (`LoraHwCaps::pa_mode` =
    `PaMode::External`): paDutyCycle 0x04, hpMax 0x07, OCP 140 mA, and the SetTxParams power byte
    equal to the requested dBm, clamped to the chip range and the board's 22 dBm cap. The B&Q
    Station G2 uses the same setting, clamped to its 19 dBm cap. Every other board keeps the
    table.
- **B&Q Station G2** (ESP32-S3-WROOM-1 N16R8, SX1262 behind a PA): released, marked Untested, not
  tested on hardware. It has `companion` (BLE and WiFi), repeater, room server, sensor, KISS modem,
  observer, the two `_uplink` images and the ESP-NOW bridge image (not in the releases: build it locally), on the RAK3112's 16 MB partition
  table. No RS232 bridge image. Headless: the screen and the GPS are not used. No battery reading.
  - **Transmit power.** `set tx` is the SX1262's drive level. A new node starts at 7 (about 27 dBm
    out), and `set tx` stops at 19 (about 35 dBm out), as MeshCore does. Above 19 the PA can burn
    out. According to resellers, the PA runs only from a 15 V USB-C PD source or a 9 to 19 V supply.
    The limit also applies to a higher value already stored on the node. ZephCore does not limit
    it.
  - **Receive gain.** `radio.rxgain` starts off, as MeshCore and the vendor advise. ZephCore starts
    it on.
  - **Power-off.** Only a reset or a power cycle wakes it.
- **LilyGo T-Beam Supreme** (ESP32-S3FN8, SX1262, AXP2101 power chip): released, marked Untested, not
  tested on hardware. Only the SX1262 version is supported, not the LR1121 one. It has `companion`
  (BLE only), repeater, room server, sensor, KISS modem and observer, on the Heltec V3's 8 MB
  partition table. No uplink or bridge image and no companion WiFi: the firmware does not use the
  board's external PSRAM.
  - **Power chip.** Set up at boot: the radio and sensor supplies on; the GPS, SD card and expansion
    supplies off. The M.2 slot's supply (DC3) is on at 3.3 V, as MeshCore and Meshtastic set it.
    The battery voltage comes from this chip. It charges at 500 mA to 4.2 V.
  - **GPS supply off.** EmberMesh does not use the GPS, so its supply stays off, as do the SD card,
    header and other expansion supplies. The screen and sensors are not used either.
  - **Battery calibration.** The voltage is the power chip's own reading. `set adc.multiplier` has
    no effect (see [CLI](#cli)).
  - **Power-off.** BOOT (GPIO0) wakes it.

## Tools

ZephCore has no backup or restore tool. To change its firmware you copy a UF2 or flash over SWD,
and nothing saves the node's identity first. EmberMesh adds `cargo xtask backup`, `restore` and
`recover` for the XIAO nRF52840, Heltec T1, Heltec T096, Heltec T114, RAK3401, RAK4631, SenseCAP Solar Node P1, Wio Tracker L1, WisMesh Tag, ThinkNode M3, ThinkNode M1, LilyGo T-Echo, LilyGo T-Echo Lite, XIAO nRF54L15, XIAO ESP32-S3,
RAK3112, the Heltec WiFi LoRa 32 V3, V4 and V4-R8, the LilyGo T-Beam 1W, the B&Q Station G2 and the
LilyGo T-Beam Supreme. How they differ from a plain flash:

- **They save the data, not only the app.** A backup holds the identity, settings, BLE bonds and
  (XIAO nRF52840, SenseCAP Solar Node P1, Wio Tracker L1, T-Echo, ThinkNode M1) the contacts, read twice and checked with SHA-256.
- **They can put the data back.** On the nRF52840 boards the UF2 bootloader only accepts writes
  below `0xEA000`, so a UF2 cannot restore data. The tools flash a small `maint` image that writes
  it over USB, then put an app back.
- **They are bound to one node.** A backup records the node's USB serial. Restoring it on another
  node is refused unless you give `--clone-identity`. On the ESP32-S3 boards the record is the
  node's MAC.
- **A restore saves the board first.** It writes a safety backup to `<dir>.before-<UTC>` before it
  changes anything.
- **None of them erases the whole chip,** except `recover` on the nRF54L15 and the ESP32-S3
  boards, which does it on purpose.
- **ESP32-S3: a flash over a foreign image needs a backup.** `cargo xtask flash` refuses a node
  that does not run an EmberMesh partition layout (stock ZephCore, Arduino MeshCore, an RNode, a
  blank chip) unless you give `--backup <dir>` with a current backup of that node.
  `--erase-data` (also needs `--backup`) erases the bond store and `/lfs` first, for a fresh
  identity. The nRF boards have no such gate.

Steps: [flashing.md](flashing.md#nrf52840-backup-restore-and-recover) and
[migrating-from-zephcore.md](migrating-from-zephcore.md#go-back-to-zephcore).

## Send queue

A packet waits in a pool of 32 until the channel is free and the duty cycle allows it. A frame
that comes in needs a free place in the same pool.

- **Forwards cannot fill the pool.** In ZephCore and MeshCore they can. While the channel stays busy,
  a forward never leaves the queue, so anyone in range who keeps the receiver busy can fill the
  pool. From then on every received frame is lost, the owner's admin commands too. EmberMesh keeps
  some places that forwards never take: 8 of 32 on a repeater, 16 on a room server and a companion,
  which send more of their own. A forward that finds no other place is dropped, as in a full pool,
  and sets the same bit (1) in the error flags that `stats-core` and the status request report.
  When a copy of it is heard later and there is a place again, that one is forwarded, as after a
  full pool in ZephCore. Not so for adverts, and for channel messages this node has read itself:
  it must not take them twice. If there is no place for both a repeated ACK and its extra
  multipart copies, the ACK itself goes.
- **A forward is dropped after waiting 30 minutes** past the time it was due. ZephCore and MeshCore
  send it however old it is. By then its sender has given up or tried again. The time is longer than
  a node waits for airtime after using up its duty cycle: about 2.4 minutes at worst, with the lowest
  limit (10%) on SF12 at 62.5 kHz. Only when many long packets wait for airtime at such a setting can the later
  ones be dropped where ZephCore would still send them.
- **The node's own packets are never dropped for their age** (replies, ACKs, adverts, room posts,
  the app's messages), and may use every place. An automatic resend (`flood.retry`) counts as a
  forward, because the packet has been sent once already.
- **A room server queues one push per client at a time.** ZephCore queues another copy each time the
  ACK does not come in time, also when the first copy is still waiting for a free channel, so
  clients that do not answer can fill the pool. EmberMesh waits until the push has left, and does
  not count that wait as a failed push.
- **A very busy node can go over its duty cycle limit for an hour or more.** The limit is an average,
  not a cap on each hour. MeshCore and ZephCore have the same rule. A node saves up to a full hour's
  allowance while it is quiet, and earns more while it spends it. At the default 10%, the first very
  busy hour can reach about 20%, or about 26% with the longest packets. With the longest packets it
  can also stay at about 16% for as long as it is that busy, because a packet may start with half its
  airtime left and the rest is not counted. Only a node whose send queue never empties gets near
  these numbers. The limit cannot be set below 10%, so if your region's law allows 10% in any hour,
  such an hour breaks it.
- **Only the node's own admin packets pass a spent duty cycle.** ZephCore up to 1.19.1 lets the queue out beyond
  the limit while a request, response, login or control packet is due, so that the owner can still
  reach a node that has used up its airtime. It does not ask whose packet it is, and it may send
  another one first. So anyone can lift the limit by sending such packets for the node to repeat.
  EmberMesh exempts only packets the node itself made (ZephCore too since 1.19.2), and then sends that packet and no other, also
  when a busy channel keeps it waiting. A repeated admin packet waits for airtime like any forward.
- **Answers to flooded logins and requests wait for airtime**, as in ZephCore. They go out inside a
  PATH packet, which also tells the client the way to the node, and PATH packets are not exempt. So
  on a node that has used up its duty cycle a flooded login gets its answer only when there is
  airtime again; a login or request sent along a known path is answered at once.
- **A reply to an admin command waits 600 ms when the command or the reply floods**, on a repeater,
  room server and sensor. ZephCore 1.19.2 sends every reply at once; before that it waited, and
  MeshCore still does. In the usual case only the command floods: the node knows the way back from
  the login and answers direct, while its neighbours are still repeating the command. If the node
  knows no way back, its ACK and its reply flood too, and the neighbours repeat the ACK. In both
  cases a reply sent at once can be lost to a collision with those repeats. In bench tests with two
  other repeaters close by, 14 of 80, 10 of 80 and 6 of 80 replies were lost without a wait, and
  1 of 80 with the waits of before 1.19.2. The ACK still goes at once, a direct reply to a command
  that came in direct does not wait, and other packets go out while the reply waits. Answers to
  logins and requests do not wait, as in ZephCore.
- **What you see.** A dropped forward is a failed transmission in the packet log, a repeated ACK
  too. With no place left this is noted before the forwarding rules (hop limit, regions, filters)
  are asked, so a packet they would have refused can be among them. There is no
  counter for it, because no ZephCore reply has a field that fits.

## Power and reliability

- A 30-second hardware watchdog restarts a hung node.
- **ESP32-S3 console log: warnings and errors only** on the repeater, room server, their uplink
  and bridge images, the observer and the KISS modem (the sensor keeps INFO; the companion logs nothing).
  Each boot still prints the version line (`WARN fw_esp: EmberMesh v...`) and the reset reason
  (`WARN fw_esp: reset: ...`), and an installed OTA update prints `ota: upload complete and
  activated`. Connection progress (WiFi joins, broker connects, SNTP) is not logged: read it with
  `get uplink.status` or `get wifi.status` / `get mqtt.status`. CLI replies are unchanged.
- After two failed boots in a row (five in an image with an [extension](extensions.md#when-the-node-keeps-crashing)),
  the node stays in a fault console (`reboot`, `dfu`, `erase`) instead of boot-looping. On the nRF54L15, `dfu` replies that it needs SWD. A power loss or a
  short power dip is not a failed boot. A crash is, even if the bootloader has cleared the reset
  reason.
- Radio sleep holds the radio in reset until the next probe. System OFF powers the board's own
  rails down (GPS, display, buzzer, PA rails).
- On the XIAO nRF54L15, System OFF also turns the LED off (it is active low), cuts the antenna
  switch power (P2.03), the battery divider enable (P1.15) and the LoRa RXEN (P1.11), and parks
  the unused IMU rail enable (P0.01) low. ZephCore leaves them as they ran. Boot restores them.
- The adaptive CAD, RX duty-cycle and low-battery power-off policies are ZephCore's. Where
  EmberMesh differs, it is in how the radio chip is driven, not what you see.
- **Low-battery mode** (ZephCore 1.19.2; repeater, room server and sensor, off by default; see the
  [CLI reference](cli.md#low-battery-mode)). The limits, the replies and the settings in `prefs.json`
  are ZephCore's. What differs:
  - The commands exist on all three roles. ZephCore documents the mode for all three, but builds
    the commands into its repeaters only, so a room server or sensor there cannot switch it on.
  - All limits are per cell. ZephCore compares them with the whole pack. The two differ on a board
    with two cells in series (the LilyGo T-Beam 1W) only.
  - The battery is read every 31 s, not every 30 s, because EmberMesh samples it every 30 s and no
    sample may count twice.
  - A hibernating nRF board restarts at least every 6 hours and reads its battery with everything
    switched on as at any boot, in case a board reads wrongly with its rails off. If the battery is
    still low it goes on waiting.
  - A press of the reset button (nRF52840, nRF54L15) or of the wake button (ESP32-S3) starts a
    hibernating node once, whatever the battery. ZephCore has no such way in.
  - External power ends a hibernation on the nRF52840 only. The nRF54L15 cannot see it (in ZephCore
    neither), so USB does not start a hibernating XIAO nRF54L15.
  - That the node hibernates is also kept in RAM across the restart, not only in the flash. A node
    whose flash cannot be written then does not start too early, again and again.
  - A hibernating ESP32-S3 is in deep sleep and wakes every 10 minutes, before its radio and WiFi
    start. The clock does not count the time asleep: after a hibernation it is behind by that time
    until it is set again. The check of admin messages against the clock is behind with it, so an
    admin packet that somebody recorded in the meantime could be replayed until then. Set the clock
    after a hibernation.
  - An ESP32-S3 does not hibernate in OTA mode or during an upload. Both end by themselves.
  - In eco, `gps on` and `gps period` are saved and act when eco ends, and `gps once` replies
    `Error, gps is off` (the text of ZephCore's `gps sync`). In ZephCore all three switch the
    receiver on in eco.
  - No ESP32-S3 board can tell external power, so the node goes by its battery, but not while a USB
    host is on the bus (not seen on the Heltec V3). ZephCore goes by an open USB console.
    `get pwrmgt.source` does not change.
  - An ESP32-S3 that hibernates before a new version is confirmed starts the version before.
- **Refusals at the receive gate.** Before a transmit, ZephCore reads the chip for an arriving frame
  twice: in the dispatcher, where a hit only holds the packet, and again a moment later in the radio
  driver, where it counts as a listen-before-talk refusal. EmberMesh's dispatcher sees only the last
  verdict its radio task published, so the first fresh read is the radio task's. A hit there holds
  the packet as ZephCore's first read does: `ref` and `streak` in `get lbt.stats` do not move, and
  60 s of it do not make the adaptive CAD one step less sensitive. The same holds for a packet handed
  over while the radio does not run the settings last asked for (see
  [Transmit guard](#transmit-guard)), also when they change during a channel check the node's
  processor runs. ZephCore counts a radio that is not configured as a failed start. A
  busy or failed channel check counts as in ZephCore.
- **`int.thresh` and lasting noise.** In ZephCore the node takes no noise-floor sample and does not
  look after its receiver while the channel reads above the threshold. The floor then cannot follow
  a lasting rise in noise, and the node can stay silent for as long as the noise lasts. EmberMesh
  goes on measuring: only an arriving frame stops a sample or a receiver check. The floor climbs to
  the noise, and the node sends again. At the default `probe.interval` that takes about 12 minutes
  for noise 20 dB above the floor and a threshold of 14, and about half an hour for 40 dB; a longer
  interval makes it longer. A node can still stay silent while the noise lasts in two cases: with a
  threshold of 3 dB or less, because the floor can stop 3 dB below the noise, and with noise far
  above the floor, because the climb is slow and ends at -50 dBm. ZephCore still sends now and then
  in such noise, for the reason in the next point. `int.thresh 0`, the default, is not affected.
- **`int.thresh` right after the receiver starts.** The radio reads any channel as quiet for up to
  8 ms after its receiver starts: after each transmit and each restart of the radio. With the
  threshold on, EmberMesh compares no reading with it in the first 10 ms, and a packet due then
  waits for the rest of them. ZephCore compares at once, so such a packet goes out whatever the
  noise. That includes the packet that both firmwares try again right after they restart a receiver
  that has read busy for too long (3 times the longest airtime, at least 10 s): in EmberMesh the
  noise still holds it. The LR1110 also starts its receiver again after every frame it receives;
  EmberMesh does not wait after that start.
- **Noise floor.** The rules are ZephCore 1.19.1's: a first reading, or one 6 dB or more below the
  floor, is taken again 10 ms later, and a reading below the thermal noise is dropped. Three things
  differ:
  - With `rxduty` on, EmberMesh switches the receiver on for a sample, then waits 10 ms, because the
    chip reads too low just after the start. ZephCore reads when the chip happens to be awake.
  - The first 8 samples after the start move the floor faster than later ones. ZephCore repeats this
    every 256 samples (about once an hour), so one sample of interference can then move its floor by
    half the difference. EmberMesh does it only after the start. A restart of the radio chip keeps
    the floor.
  - A dropped reading still counts for the check that finds a jammed receiver. Otherwise a receiver
    that reads nothing but the bottom of the scale would never be reset.
- **Recalibration for temperature** (SX1261/SX1262, LR1110 and LR2021 radios). The baseline
  temperature is set when the recalibration is requested, not after it runs. The radio service runs
  it only when the radio is configured and not receiving, sending or probing the channel. Until then
  it stays pending. If it fails, it is tried again, up to 3 times in all. A missing temperature
  reading is retried after 15 s, and after 3 misses in a row the check falls back to hourly. On the
  SX1261/SX1262 EmberMesh calibrates what ZephCore 1.19.2 does (the 64 kHz RC oscillator and the
  image rejection), then also writes again every register a calibration may reset.
- **LR2021 CAD then TX.** The chip does channel-activity detection and starts the transmission
  itself. This works while the frame's airtime plus 25% plus 50 ms fits the chip's 24-bit timeout
  (about 524 ms, so an airtime of up to about 379 ms). A longer frame uses the host CAD path: the
  host runs one CAD, then starts the transmission. Either way the node does not transmit on a busy
  channel.
- **SX1261/SX1262: no second oscillator start after the CAD.** ZephCore runs a CAD that ends with
  the oscillator off, then starts the transmission. On a board whose radio module has a TCXO (most
  do), the chip waits the TCXO's start-up time again, 5 ms on most boards. The listen-before-talk
  slot allows 3 ms, so a node in the next slot could still find the channel clear. EmberMesh loads
  the frame first and lets the chip go from a clear CAD straight to transmit at its lowest power
  (-9 dBm, -17 on the SX1261), which keeps the oscillator running. It stops that start at once, sets the antenna
  switch and the real power, and sends the frame from its beginning. The slot length is unchanged.

## ESP32-S3 light sleep

The XIAO ESP32-S3, RAK3112, LilyGo T-Beam 1W, LilyGo T-Beam Supreme and B&Q Station G2 repeater, room
server and sensor images sleep between events, as
ZephCore's light-sleep repeater builds do. The RAK3112 sleep passed a hardware soak of about 26 h
on a power-only cable, answering the radio while asleep. The XIAO images share its code and differ
only in the board's pins: they have the user button, which the RAK3112 lacks, and the radio's
RXEN line. The button wake has not been soaked on a XIAO yet. The sleep is gated by the stored
`powersaving`
setting (`prefs.json` is unchanged: the same `pwr_sav_en` and `pwr_sav_set`, which ZephCore also
writes). The chip stays awake while `powersaving` is off, and otherwise sleeps until the next timer
of the mesh or the next radio interrupt.

- **Default: on for a new repeater or room server, off for a sensor**, as in ZephCore (where only
  the light-sleep repeater and room-server builds default to on). A node that already stored the
  setting keeps it: one moved in place from ZephCore keeps ZephCore's value, and one that ran an
  earlier EmberMesh keeps its stored `off`. The default is `DEFAULT_ON` in
  `fw-esp/src/pure/power.rs`. A XIAO node that stored `powersaving on` earlier, or came from
  ZephCore with it on, now sleeps after its awake window; `powersaving off` keeps it awake.
- **Awake window.** The node never sleeps in the 10 minutes after boot, and 10 minutes after each
  user action: a press of the XIAO's user button (GPIO21; the RAK3112 has none) or a byte typed on the USB
  console. `powersaving on` reports the time left (`on - After 540 s (console window)`).
- **USB.** The USB-Serial-JTAG stops while the chip sleeps, so the host loses the device. The node
  stays awake while a USB host is on the bus (the port's start-of-frame counter, sampled every
  5 s, and again 3 ms later when it has not moved, since it also stands still while the chip sleeps), so a console that is open keeps working past the window. ZephCore keeps the same rule from
  the USB stack's own bus state. A cable plugged into a node that is asleep is noticed at the next
  wake (within 5 s); if the host gave up enumerating by then, unplug and replug it, press the
  button, or reset the board.
- **Radio.** The radio's interrupt (DIO1) wakes the chip, so a frame is not missed; the node does
  not sleep while it sends, while a frame is arriving, or before the radio is up. The chip's
  receive state is not touched.
- **Never asleep:** the companion, KISS modem, observer, the `*-uplink` and bridge images (the WiFi
  and Bluetooth radio hold the chip awake for as long as they run, and the RS-232 bridge and KISS
  are cable links), the OTA mode, and a halt or power-off.
- **Clock.** Sleep time is counted by the chip's slow RC clock, so the wall clock runs fast while
  the node sleeps: ZephCore measured +170 to +490 ppm on a XIAO. EmberMesh does not correct it yet.
  Mesh time sync and a GPS or app clock set correct it, as they do for any other drift.
- **`get pm`** differs from ZephCore's reply (see [CLI](cli.md)): the sleep and wake-cause counts
  are not available, the time awake is.

## Experimental crypto v2 (bench image only)

A companion built with `cargo xtask build <board> companion --crypto-v2` (nRF52840 companions;
files named `<image>-cryptov2`) can speak FluxCore's "crypto v2": AES-128-SIV with a 16-byte tag,
compatible with FluxCore (`beala/MeshCore`) nodes. It is experimental: it is not in `build all`,
in any release or in any signed image, and its crypto has not been reviewed for release. Every
image you download answers as before; nothing below exists in it. Usage:
[cli.md](cli.md#crypto-policy-experimental).

- **Per peer, not on the air.** Nothing announces v2. Each contact and channel has a policy:
  `legacy` (the default: send v1, accept v1 and v2), `v2` (send v2, accept both) or `v2only` (send
  v2, refuse v1). A v2 send that does not fit fails as too long; it never falls back to v1.
- **What v2 does not promise.** `v2` still accepts v1, so a forged v1 packet keeps v1's 1 in
  65,536 chance per try from its 2-byte MAC. Only `v2only` closes that, for that peer. There is no
  new replay protection: v2 is deterministic (no nonce), so a recorded v2 packet still verifies
  when it is sent again, and only the message timestamps and the seen-packet table stop it, as for
  v1. No direction is bound into v2, so between two nodes whose 1-byte hashes collide a packet
  can be reflected back to its sender and still verify. Channel members can still impersonate
  each other.
- **Stricter upgrade rules than FluxCore.** FluxCore moves a contact, and a private channel, to
  v2 after one verified v2 packet, with no freshness check. EmberMesh:
  - upgrades **chat contacts only**, from legacy to v2, and only on a direct text message (plain or
    signed) whose timestamp is within 5 minutes of a valid clock and newer than the last message
    accepted from that contact. The check runs after the message has been verified and
    delivered, never on the bare packet, so a recorded or reflected old v2 packet upgrades no one.
    A node without a valid clock never upgrades; set the policy by hand. The record of the last
    accepted timestamps is kept in RAM only: after a reboot, a recorded authentic v2 text replayed
    while its timestamp is still within 5 minutes of the clock can upgrade its sender. That is
    accepted: the peer has spoken v2.
  - **never upgrades a channel**. A channel accepts v2 under `legacy`, but stays `legacy` until you
    set it, so one v2 member cannot switch a shared channel and cut off the v1 members.
  - keeps a contact you set to `legacy` **pinned**: it is never upgraded again automatically.
  - **never downgrades**. If an upgraded contact goes back to v1 firmware, your messages to it fail
    silently until you run `set crypto <contact> legacy`.
  - lets automatic upgrades hold at most 16 of the 32 entries: past that, or in a full table, an
    upgrade evicts the oldest automatic one, so peers that speak v2 cannot crowd out what you set.
    A setting of yours into a full table also evicts the oldest automatic entry; a table full of
    your own settings takes no upgrade.
- **`/crypto_pol`.** The table is its own file (magic `EMC1`, up to 32 entries of a kind byte, an
  8-byte key and the policy; 325 bytes), written atomically and retried until it lands. A contact
  is keyed by its public key prefix, a channel by `SHA-256("emc-pol" ‖ secret)[..8]`. A file that
  is damaged or cannot be read loads as an empty table and is reported on the console and through
  the v-contact at boot. **This is a downgrade:** until you act, every peer is legacy, so a
  `v2only` contact or channel accepts v1 again and nothing is sent in v2. The damaged file is
  kept (no upgrade and no setting is saved over it) until `set crypto reset` starts an empty
  table. Deleting a contact, or a full contact table overwriting it, removes its entry. ZephCore
  and the release images ignore the file.
- **Only the companion, and only chat contacts.** Repeaters, room servers and sensors have no
  policy: they send v1 and refuse v2, as FluxCore's do. So the companion never seals v2 to a
  repeater, room server or sensor contact (logins included), whatever `/crypto_pol` holds, never
  upgrades one, and refuses `set crypto <contact> v2|v2only` for one (`Error: not a chat
  contact`). Anonymous requests to the companion itself are accepted as v1 only.
- **Everything to a contact follows its policy,** remote CLI and find-me replies included; a reply
  too long for v2 is dropped, never sent in v1. Damaged-packet recovery skips v2 frames and never
  uses the key of a `v2only` contact or channel (it repairs v1 frames, which those refuse). The
  app is not told which scheme a message used.
- **Commands.** `get crypto`, `get/set crypto <contact>`, `get/set crypto.ch <channel>`,
  `set crypto ... clear`, `set crypto reset`, on the console and in the app's CLI, never from a
  remote contact.

## Misconceptions

Claims about ZephCore and MeshCore that look true from reading one function and are not.

- **"A remote admin can read the private key by sending `get prv.key` with timestamp 0."** Not on
  MeshCore 1.19.0 or ZephCore 1.19.0. `get prv.key`, `erase`, `log`, `stats-*` and `set freq` run
  only when the sender timestamp is 0 (`CommonCLI.cpp`), but a remote command only reaches
  `handleCommand` through the repeater's or room server's text handler, which first needs
  `sender_timestamp >= last_timestamp` and then skips the command when the two are equal
  (`is_retry`; MeshCore `examples/simple_repeater/MyMesh.cpp` lines 842-874 and
  `examples/simple_room_server/MyMesh.cpp` lines 457-481, ZephCore `app/RepeaterMesh.cpp` lines
  969-1000). A timestamp of 0 is therefore either older than the client's mark (refused) or equal
  to a mark of 0 (a retry, answered with nothing). The mark is never below 0, and a login, which a
  client needs before it is an admin, needs a timestamp above the mark, so the mark of a client
  that has logged in this boot is above 0. On MeshCore the mark is RAM only and is 0 for every
  client after a reboot, and a timestamp of 0 is then a retry. ZephCore 1.19.0 starts every mark at
  the boot clock less 10 s, so a timestamp of 0 is refused outright. The sensor accepts only a
  strictly newer timestamp. `set prv.key <hex>` has no timestamp gate and runs remotely on all
  three firmwares. A companion has no replay check on remote CLI, but its remote command set does
  not include `get prv.key`, `erase`, `log` or `stats-*`. EmberMesh does not rely on this: it runs
  every remote command as remote (with a timestamp of at least 1), so the local-only commands are
  refused to a remote sender even if the replay check let a timestamp of 0 through.

## Not available

These exist in ZephCore or MeshCore but not in EmberMesh yet. Plan for the missing feature before
you move a node.

| Feature | Status |
|---|---|
| Other ESP32-S3 boards | Not supported. Only the XIAO ESP32-S3, LilyGo T-Beam 1W and LilyGo T-Deck (released) and the RAK3112, Heltec WiFi LoRa 32 V3, V4 and V4-R8, B&Q Station G2 and LilyGo T-Beam Supreme (untested) have images |
| ESP32-S3: battery reading | Only on the Heltec V3, V4 and V4-R8, the T-Deck, the T-Beam 1W and the T-Beam Supreme. Not on the XIAO ESP32-S3 (no divider), the RAK3112 or the Station G2 |
| Observer role (WiFi, MQTT) | ESP32-S3 only; released for the XIAO ESP32-S3 (RAK3112 test only). See [Observer](#observer). `uplink.*` commands: not available |
| Over-the-air updates | See [Over-the-air updates](#over-the-air-updates). Not on the ESP32-S3 sensor and KISS modem or the nRF54L15: `start ota` replies `Err: no OTA in this build - flash over USB` |
| Companion WiFi | ESP32-S3 only (in the normal companion image): the XIAO ESP32-S3 and T-Beam 1W companions, and the RAK3112, Heltec V4-R8 and Station G2 companions (marked Untested). See [Companion WiFi](#companion-wifi) |
| Companion UI tags, device-UI queued messages | Not ported. ZephCore uses them only on boards with a joystick or keyboard, and EmberMesh has none |
| LR2021 radio | Only on the AB Labs XIAO LR2021 carrier (a XIAO nRF54L15). Its images are built, not released, until the hardware tests and a 24 h soak pass. Its Semtech firmware patch (PRAM) is vendored under the Clear BSD licence, which grants no patent licence (as in ZephCore). Other LR2021 boards and other chip families (SX127x, STM32WL): not supported. The LR1110 is supported only on the Seeed T1000-E and the Elecrow ThinkNode M3 (untested; see [Boards](#boards)) |
| AB Labs XIAO LR2021 carrier | The board reports `AB Labs LLC Xiao-nrf54 LR2021` (the BLE model string is the same, ZephCore's differs). Transmit power is capped at 17 dBm (ZephCore's PA limit; `set tx` above it is clamped). No I2C. The radio interrupt reaches the chip through a hand wire from D8 to D0. The LED stays active low, as on the XIAO nRF54L15 (ZephCore's devicetree says active high). Flashed only with `cargo xtask ... xiao54lr --serial <probe>` |
| Boards beyond XIAO nRF52840, Heltec T1, Heltec T096, RAK3401 1 W, LilyGo T-Echo, RAK4631, Seeed T1000-E, SenseCAP Solar Node P1, Heltec T114, Wio Tracker L1, WisMesh Tag, ThinkNode M3, ThinkNode M1 and LilyGo T-Echo Lite (the last seven not yet tested), XIAO nRF54L15, AB Labs XIAO LR2021 carrier, XIAO ESP32-S3, RAK3112, LilyGo T-Deck, Heltec WiFi LoRa 32 V3, V4 and V4-R8, LilyGo T-Beam 1W, B&Q Station G2 and LilyGo T-Beam Supreme | Not supported |
| Radiacode radiation meter over Bluetooth (ZephCore 1.19.1 `get/set rad`, `set rad duty`, repeater and room server) | Not available. The settings a ZephCore 1.19.1 `prefs.json` holds for it (`rad`, `rad_int`) are kept, clamped as ZephCore does, and saved, so a node moved from ZephCore and back loses none; EmberMesh does not act on them |
| Native Linux target | Out of scope |

## Taken from ZephCore 1.19.2

These changes of ZephCore 1.19.2 are in EmberMesh. What is left out is under
[Not yet ported](#not-yet-ported-from-zephcore). Where upstream MeshCore 1.19.0 behaves differently
(multipart ACKs, floods of 63 hops), EmberMesh follows ZephCore.

| Fix | EmberMesh |
|---|---|
| Bluetooth sleep clock accuracy of 500 ppm, for crystals that are far off (nRF52840, nRF54L15) | The same |
| Status and telemetry answers of other nodes reach the app whole (up to 168 bytes, were cut at 120) | The same |
| `cad.auto` counts its statistics down by probes (every 1440), not by time, so it also works at long `probe.interval`s | The same |
| `set lat`, `set lon` and `set int.thresh` refuse what is not a number in range | The same replies |
| A WiFi name over 32 bytes, or a password that is not 8 to 63 bytes, is refused (`set wifi.*`, `set uplink.wifi.*`, the observer's `set wifi.*`) | The same replies, with one difference: an empty WiFi name is still accepted and clears the field, where ZephCore 1.19.2 refuses it. An empty password means an open network in both |
| A full offline message queue that drops the message the app was just handed and has not confirmed no longer makes the next request remove a second one | The same. A full queue drops its oldest channel message, else its oldest one; the queue size is EmberMesh's own |
| A repeater does not answer a request for its regions, owner or clock whose reply path is badly encoded or longer than the request | The same |
| A repeater, room server or sensor answers a request that came over a long flood path with what fits, where MeshCore sends nothing: fewer neighbours (the count says how many, so the app asks for the rest) or access list entries, fewer telemetry values, a shorter owner info. A region list too long for any reply is answered with the names that fit | The same |
| SX1262: register 0x08A3 is cleared and kept across the chip's sleep, instead of bit 0 of 0x08B5 set, against a receiver that locks up or overloads next to a strong transmitter | The same register, value and moments. ZephCore then removed the AGC reset (`get agc.reset.interval` answers `Removed - AGC reset not needed`); EmberMesh still has it, with its old reply |
| The SX1262 is recalibrated when the board's temperature has moved by 5 °C, and a node that sends at least once a minute no longer skips it (all radios) | The same rule; see "Recalibration for temperature" above |
| The smallest listen-before-talk window is 16 slots, was 10, so two repeaters that forward the same packet pick the same slot less often | The same |
| The radio's crystal oscillator (TCXO) gets 5 ms to start, was 10, on boards where that is enough | The same, on the T-Echo, ThinkNode M1, XIAO nRF54L15, XIAO ESP32-S3 and Station G2. The T-Echo Lite, which ZephCore does not have, keeps 10 ms |
| Low-battery mode: `lowbatt`, `lowbatt.mv`, `eco` | The same commands and replies, with the differences in [Power and reliability](#power-and-reliability) |
| `start gdfu.proxy` with the GDFU Companion bootloader | The same replies on the local console and from the app over USB or Bluetooth. Over the mesh it is an unknown command on every role, where ZephCore takes it from a remote admin. Refused from an app connected over WiFi, as `start dfu` |
| A multipart ACK counts as the same packet as the plain ACK, so a node handles and repeats only one of them (upstream MeshCore 1.19.0 does not do this) | The same |
| An ACK that finds the packet pool full counts as seen, so the copies that follow it are dropped | It counts as seen only if at least one copy could be queued |
| Taking a packet back out of the list of packets already seen removes every copy of it (upstream MeshCore 1.19.0 removes one) | The same |
| A backoff before a transmit pauses while a frame is received and then runs on, instead of being drawn again, so a node that has waited long goes first | The same. The start of a reception is its end less its airtime. It is not known after a damaged frame, or while the frame is still being read from the radio; then the wait is drawn again, as there |
| A packet whose transmit fails is sent once more | The same. As in ZephCore, a transmit the radio did not finish uses none of the duty cycle, although part or all of it may have been on the air. So a node whose radio keeps failing can send up to two frames per packet that its duty cycle does not count, and go over the limit. The packet log shows such a transmit as failed; the airtime counters leave it out |
| The fixed waits before a reply are gone: message ACKs, answers to logins and requests, and CLI replies are queued at once (were 200, 300, 600 and 1000 ms). The second of two ACKs (`multi.acks`) still follows 300 ms after the first | The same, except that a repeater, room server or sensor still waits 600 ms before a CLI reply when the command came in by flood or the reply floods (see [Send queue](#send-queue)). A CLI reply leaves after the ACK of its command. If that ACK was flooded, the reply is flooded too, even when a path to the admin was learnt in between, because a direct packet would overtake the ACK; ZephCore sends it direct |
| Only the node's own admin packets pass a spent duty cycle; a repeated one waits like any forward | The same; EmberMesh did this before. See [Send queue](#send-queue) |
| A flood that has already gone 63 hops is not repeated (upstream MeshCore 1.19.0 repeats it) | The same |
| The app's setting for extra ACKs is read as off unless it is 0 or 1 | The same |
| The observer takes 150 to 2500 MHz and SF5 to SF12 (was 300 to 1000 MHz and SF7 to SF12) | The same, except that a frequency above 960 MHz is refused with `ERR freq must be 150-960 MHz`, because no observer board's radio can tune to it |
| The observer writes `"`, `\` and control bytes of the node name as JSON escapes, and cuts the escaped name at 63 bytes | The same, with the two differences in [Observer](#observer), item 1 |

## Limits of its own

- **Contacts.** A companion holds 350 contacts, 450 on the nRF54L15. ZephCore 1.19.2 lowered its
  default from 350 to 250; EmberMesh did not, so that a longer list survives the move.
- **Offline messages.** The companion keeps 256 messages for an app that is away, of any length.
  ZephCore 1.19.2 counts bytes instead, so with short messages it keeps more of them.
- **Neighbour ages.** Both show the time since a neighbour was heard. ZephCore 1.19.2 counts it on
  the uptime, EmberMesh on the clock, and moves the entries along when the clock is set.
- **Room server posts.** ZephCore's timer between two posts fires one millisecond after it is due,
  EmberMesh's when it is due. With several clients a post can go to another client first.

## Not yet ported from ZephCore

EmberMesh follows ZephCore 1.19.2 (its conformance oracle) except for these.

| ZephCore | EmberMesh |
|---|---|
| No AGC reset (1.19.2 answers `Removed - AGC reset not needed`) | The AGC reset stays until a bench test shows that it is not needed, with the reply of 1.19.1 |
| `get cad.stats` prints two more burst counters (`/c<re-reads>/l<below floor>`) and per level the probes that saw a preamble but decoded nothing (`<n>u`) | The 1.18.2 fields only (the second readings are made, but not counted). CAD is always 4 symbols, ZephCore's default (its `lbt.cadsym` exists only in LBT-logging trial builds) |
| Replay marks start at the boot clock less 10 s on every boot | Marks persist across reboots, and admin traffic must be within an hour of trusted time (see [Security and access](#security-and-access)) |
| Forwarder role (two radios) | Not available |
| RAK3401 image on a RAK4631 core puts the unused SX1262 to sleep | Not applied |
| LR2021 SDK v2.1.0 (PRAM 0x16, new PA tables) | The older PRAM and tables |

## Status

EmberMesh has run on hardware on the boards listed in the [README](../README.md). The XIAO
nRF54L15 and the ESP32-S3 boards are the newest. For the nRF54L15 a long soak and the downgrade
check were still open when this was written. The XIAO ESP32-S3 round trip from ZephCore and back
was tested; the RAK3112 has not been soaked.
