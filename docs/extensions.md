# Repeater extensions

An extension adds features to the repeater without changing the repeater's own code. It is a Rust
type that is linked into your own firmware image. This page is for a firmware developer.

The released images have no extension. The interface and its storage are in the `embermesh` crate
(`embermesh/src/extension/`). `RepeaterRole::with_extension` links an extension into the repeater.
A repeater with an uplink or a bridge cannot have one: the build fails.

## The hooks

You implement the trait `RepeaterExt`, with `type Host = ExtHost`. `NoExt` is the build without an extension: it takes no
memory and does nothing.

| Hook | When it is called | What you do |
|---|---|---|
| `early_boot` | Before the radio and the role start | Read the guard record, count the boot, write it. You get the number of failed starts in a row ([When the node keeps crashing](#when-the-node-keeps-crashing)) |
| `boot` | The identity and the owner's settings are loaded | Load your state, work out the overlay |
| `channels` | A group packet arrived | Give the channels with that hash |
| `on_group_data` | A datagram on one of your channels (the first copy; texts are dropped) | Copy it and return. The repeater still forwards the packet |
| `on_node_heard` or `on_advert` | An advert with a valid signature | Note the node. Implement one of the two: `on_advert` also gets [how the advert came here](#how-far-a-packet-came) |
| `allow_forward` | Before a packet is forwarded | Return `false` to refuse it. Change nothing |
| `overlay` | The role needs a setting | Return the settings you override |
| `cli` | A command line arrived, from the console or a remote admin | Answer your own commands. A remote admin gets up to 160 bytes |
| `poll` | Once per step of the role | Work through what you queued |
| `next_wake` | The role plans its sleep | Say when you need `poll` again |
| `next_send`, `on_sent` | After `poll` | Give a packet to send; learn what became of it |
| `persist` | You asked for it in `poll` or `cli` | Write your state |
| `before_halt` | Before a restart or power-off | Write what must not be lost |
| `on_switched_off` | The owner switched your extension off | Wipe secrets from RAM ([Switching an extension off](#switching-an-extension-off)) |

Rules:

- Only the `async` hooks touch flash. The others must return quickly.
- Store first, then send. The role does not ask for packets while a `persist` is outstanding. A
  packet it already took does not wait for the write, so hand over only what may go out if the write
  fails.
- The role takes at most two packets a step, and at most three may wait or be on the air at once. One
  packet that another part of the node is sending counts too. `NoBuffer` means: try again later.
- Your packets wait in the normal transmit queue for the duty cycle and for a free channel. They do
  not wait for a radio preset: while none is set, the node drops each packet it would send, although
  you got `Queued`.
- `allow_forward` can only refuse. `repeat off` and the owner's other rules stay in effect, and a
  packet you refuse is in no drop counter.
- The role slows down an extension that always wants more. It wakes itself again after 1 second when
  no buffer was free or two polls in a row asked for `persist`, and after 20 ms when a poll got
  nothing done.
- A restart you ask for in `poll` waits until the node has been up for two minutes, so the owner has
  time for `ext off`, which cancels it. A restart from `cli` runs at once.
- The host does not limit how often you ask for `persist`. Each one wears the flash, so collect
  changes and write them together.
- `on_node_heard` and `on_advert` can carry an old timestamp: anyone can send a recorded advert again.
- Keep your state in a `static`, not on the stack. The stack of the nRF boards is small.

`boot` and `poll` get an `ExtEnv`: the time, two random number generators, the public key, the battery
voltage, the packet counters and the airtime of a packet. `sign_reserved` signs a message with the
node's key, but only a message that starts with the reserved prefix (`RESERVED_SIGN_PREFIX`).
`shared_prk` gives a key shared with another node ([below](#a-key-shared-with-another-node)). There is
no other way to the private key.

| Generator | For | If the hardware source fails |
|---|---|---|
| `rng` | Delays and the like | Nothing checks its output |
| `tested_rng` | Nonces and padding | A block of 16 bytes that repeats the one before it is never handed out: the node restarts |

`tested_rng` is `None` where the platform has none, as in most host tests. The nRF52840, the nRF54L15
and the ESP32-S3 have one. Without it, leave out what needs it, and do not take `rng` instead. The check
finds a source that is stuck, not one that is merely poor. The last block stays in RAM for the next
comparison, so do not take a secret from `tested_rng` that you must wipe later. Do not make long-term
keys with either generator.

`before_halt` says why the node halts. `OnRequest` is a restart somebody asked for: `reboot`,
`start dfu`, `start ota`, or your own restart with that cause. `Other` is everything else, such as a
power-off, a low battery, the restart after an update was uploaded, or a phone's request for the
bootloader. After a factory reset (`erase`) no hook runs any more.

### A key shared with another node

`shared_prk(peer, salt)` returns 32 bytes that your node shares with the node that has the public key `peer`.
Both get the same ones for the same salt. They are HMAC-SHA256 with `salt` as the key over the secret that
MeshCore shares between the two nodes (X25519), which is the extract step of HKDF. You do not get that secret
itself, because MeshCore encrypts direct messages under it.

**Who can compute it:** only someone who holds the private key or the MeshCore shared secret of one of the two
nodes. Besides the nodes themselves that can be:

- the host of a KISS modem, which may ask for the shared secret (`HW_CMD_KEY_EXCHANGE`, part of the KISS
  protocol)
- an app that exports the private key
- whoever types `get prv.key` on the console
- whoever has a backup of the node

**The salt** must start with `RESERVED_SIGN_PREFIX`, go on after it, and not end in a zero byte. HMAC pads a
short key with zeros, so a salt with and one without the zero would give the same result. Use another salt for
each purpose.

**What you must do with the result:**

- **Put both public keys into what you derive from it** (the `info` of HKDF expand), in an order both nodes
  agree on. The same node's key can be written in a few ways: with the other sign bit, or changed by a point of
  small order. All of them give the same result.
- **Tell the two directions apart.** Both nodes have the same key, so anyone can send your own message back to
  you, and it checks out. Derive one key per direction, or authenticate the sender and the receiver in each
  message.
- **Ask for proof with a fresh challenge.** The result is always the same for the same two nodes and salt, and
  getting one does not show that the other node exists or agrees. An answer under the key to a random number you
  just sent does. Do not use the result as a one-time key.
- Do not log it. It is wiped when you drop it, but a copy you make is not: wipe that yourself, also in
  `on_switched_off`. The wiping is not complete: copies of the result and of the MeshCore secret can stay in
  unused stack memory until something overwrites them.

**It is `None`** for any other salt, for your node's own key, and for a `peer` that is no valid key: not a curve
point under RFC 8032, or of small order. Then there is no shared key: do not go on with a fixed one. Your own key
is recognised as it is and with the other sign bit, not when it was changed by a point of small order.

A node whose private key is not clamped gets a different result from its peer, so the two have no key in common.
`set prv.key` and the app's key import refuse such a private key. Only a key file from elsewhere could hold one.

**It is slow, and the repeater does nothing else meanwhile:**

| | nRF52840, calculated from the machine code |
|---|---|
| Time | About 55 ms, as long as checking one signature |
| Stack | About 3.2 KB, less than checking a signature (7.3 KB) |

- Ask for at most one key in a `poll`, with a second or so between two. Do not go through your peers in `boot`.
- Ask only for nodes on a list you have authenticated, never for any node you hear. A valid advert is no limit:
  anyone can make as many keys as they like and sign an advert with each.
- Keep the results in a cache of a fixed size, and limit how often you ask, also for nodes on the list. Else a
  packet with a forged sender can keep the node busy.

### Commands that carry a secret

List how such a command starts, and the console echoes `*` for everything after it:

```rust
const SECRET_LINES: &'static [&'static [u8]] = &[b"my key "];
```

- You get the whole line in `cli`, as it was typed. Do not repeat the secret in a reply or a log, and wipe your
  copies.
- The start is compared byte for byte, after leading spaces and a request tag (`xy|`). **Take only lines that are
  written exactly so.** The console shows a mistyped line, such as `My key ...` or `my  key ...`.
- The stars also appear while the extension is off, left out of a start or during a `region load`. The answer is
  then `Unknown command`, as when you return `NotMine`. The repeater's own commands never see the line, because
  some of their errors repeat it. So choose a start that no command of the repeater has.
- The fault console echoes nothing.
- The stars hide the secret on the node's console only. A terminal program with local echo still shows it. A
  remote admin's line arrives encrypted, and what the admin's app shows is up to the app. Refuse the line for
  `Sender::Remote` if it must not travel by radio.
- The build fails if a start has fewer than two characters, begins with a space or has `|` as its third character.

### Commands you never get

These lines go straight to the repeater's own commands, with or without a request tag, from the
console and from a remote admin:

- Lines with a secret of the repeater: `password <pw>`, `set guest.password`, `set ro.password`, `set prv.key`,
  `set bridge.secret`, and the WiFi and MQTT passwords. A mistyped line is not recognised, and you get
  it like any other: do not log or store lines you do not know.
- What the owner needs to get the node back: every line that starts with `reboot`, `clkreboot`,
  `erase`, `start ota`, `stop ota`, `start dfu`, `poweroff` or `shutdown`.
- `ext`, alone or followed by a space and anything else.

### How far a packet came

`GroupRx::hop_info` and `AdvertRx::hop` give the route type and the path length byte as received.

**None of it is signed.** Whoever sends or forwards a packet can write any route, hop count and hash
size. Never take it as proof that a node is a neighbour.

| Packet | `flood_hops` | What it means if nobody lied |
|---|---|---|
| Flood | `Some(0)` | Heard from its sender |
| Flood | `Some(n)` | `n` repeaters forwarded it |
| Direct | `None` | Not known. It is from a neighbour, or repeaters carried it to the end of its path. Both arrive with an empty path |

- For a direct packet, `hash_size` can be a hint. MeshCore sends a packet for its neighbours with 1 byte
  per hop, and forwarding keeps the number. So if nobody lied, a direct packet with more than 1 was most
  likely sent along a path. With 1 it can be either.
- An advert with `shared` set carries the mark of a node that sends it from its memory. The node it names
  need not be near, whatever the hops say. `shared == false` proves nothing: anyone can send a recorded
  advert again without the mark.
- Only the first copy of an advert is reported. So whoever gets a copy to your node first decides the
  route, the path and the mark you see.

## Switching an extension off

The owner has the last word. These commands work on the local console and for a remote admin. The
repeater answers them itself, before your `cli`:

| Command | Effect |
|---|---|
| `ext` | Shows `on`, `off`, `off until the restart`, `off until the restart, the node crashed too often` or `off until the restart, for the update` |
| `ext off` | Stops the extension at once, and keeps it off over restarts |
| `ext on` | Lets it start again at the next restart |

`ext off` works in this order:

1. No hook runs any more, except the one in step 3. The packets that wait are dropped.
2. The node saves the switch in `/x/off`.
3. It calls `on_switched_off`, once, also if step 2 failed. Wipe your secrets from RAM here. The hook
   gets no storage and returns nothing. Return quickly.
4. The owner gets the reply.

If your hook crashes or hangs, the node restarts, and your extension stays off, because the switch is
already saved. Only if step 2 failed does it start again then. The hook does not run when the extension was
not running: after `ext off` in a start without it ([When the node keeps crashing](#when-the-node-keeps-crashing))
there is nothing to wipe, because none of its hooks ran in that start.

After a factory reset (`erase`) the hook is not called either. Your secrets then stay in RAM until the
restart that follows.

While the extension is off, none of its hooks runs, not even `before_halt`. Its channels are closed,
its settings give way to the owner's, its waiting packets are dropped, and what it had not stored is
lost. Its files stay. A packet whose transmission has already started may finish; after that nothing
of the extension is sent, no repetition by `flood.retry` either. (A direct datagram of another node
that waits for such a repetition can lose it until the transmitter is idle. If `flood.retry` was set to
0 just before, one direct packet that already waited for its repetition can still go out.)

If the switch cannot be saved, the reply says so, and `ext off` then holds only until the restart. The
node tries to save it once more before it restarts or powers off. The switch is the file `/x/off`. If
the node cannot read it at boot, the extension stays off.

`OK` says that the switch is saved, no more. The timestamp that stops a replay of a remote command is
written just before it, as for every remote command. If only that write fails, the node tries again
in the next step, and once more before a restart by command.

During a `region load` the switch does not work: `ext off` or `ext on` ends the load, or becomes an
entry of the list if the line is indented. Send it again after the load.

## When the node keeps crashing

The node counts the starts in a row that failed. A start failed if the node crashed, or if the
watchdog reset it. The count goes back to 0 when the node has run well for a minute, and after a
restart somebody asked for, a press of the reset button or a power loss.

| Failed starts in a row | What happens at the next start |
|---|---|
| 1, 2 | A normal start |
| 3 | A normal start, and your extension should undo what it changed last. The role does nothing: you get the number in `early_boot` |
| 4 | The repeater runs without the extension until the next restart. No hook is called. `ext` says so |
| 5 | The node stays in the fault console, off the air: it fails without the extension too. An image without an extension stops there after 2 |

The numbers are constants in `embermesh/src/extension/crash.rs`, one set for all chips.

At 4, nothing is written to `/x/off`. After a minute the count is 0, so the next restart tries the
extension again. The node does not restart by itself, so the extension stays out until somebody
restarts it, however long that takes. Until then, the owner can use the switch as always: `ext off`
keeps the extension off after the restart too, and `ext on` lets it start at the restart.

The limits are the same while the owner has switched the extension off: such a node also stops in the
fault console after 5 failed starts, not after 2.

**Anyone who can crash the node can cause both steps.** So:

- A rollback must never lower a replay floor, a revocation or a key version. Keep these apart from what
  you roll back.
- Do not make the extension the only thing that enforces a security rule. At 4, and after `start ota`
  on the ESP32-S3, the repeater runs
  without it, and forwards what the extension would refuse.

**Updates over WiFi (ESP32-S3).** `start ota` starts the node without the extension, so that you can
replace one that crashes at every start. `ext` answers `off until the restart, for the update`. Nothing
is written to `/x/off`, and the next normal start has the extension again.

What this does not catch:

- An extension that crashes later than a minute after the start. Each such crash counts from 0, so the
  node restarts again and again. Count these crashes yourself, in the guard record.
- A bad update of an ESP32-S3 over WiFi. A new image is unconfirmed until it has run for a minute. If it
  fails twice in a row before that, the node goes back to the old image ([ota.md](ota.md#revert-after-a-bad-update)),
  which counts from 0. So your extension never sees 3 there. A confirmed image, or one flashed over
  USB, goes through all the steps.

`early_boot` runs under the 30-second watchdog, so a start that hangs there counts
as a failed one.

## Overriding settings

A `PrefsOverlay` replaces some of the owner's settings while your extension runs. The saved
settings do not change: `get` shows the owner's value, and `set` saves a new one that takes effect
when your override ends. Report a change with `overlay_changed`, so that the advert timers follow. Units and ranges are those of the CLI `set` command:

| Key | CLI setting | Values |
|---|---|---|
| `FloodRate` | `flood.rate` | 0 to 255 |
| `FloodAdvertGap` | `flood.advert.gap` | 0 to 1440 minutes |
| `FloodMax` | `flood.max` | 0 to 64 hops |
| `FloodMaxUnscoped` | `flood.max.unscoped` | 0 to 64 hops |
| `FloodMaxAdvert` | `flood.max.advert` | 0 to 64 hops |
| `LoopDetect` | `loop.detect` | 0 off, 1 minimal, 2 moderate, 3 strict |
| `FloodAdvertInterval` | `flood.advert.interval` | 0, or 3 to 168 hours |
| `AdvertInterval` | `advert.interval` | 0, or 60 to 240 minutes, in steps of 2 |

`set` refuses any other value and keeps the old one. `clear` puts the owner's value back.

## Storage

`ExtStore` keeps your files in the directory `/x/`. It has three parts.

**Guard record.** Up to 32 bytes for counting boots. `read_guard` has three answers: never written,
the bytes, or unreadable. Unreadable is not the same as never written: the old counts are lost, so
do not start again from zero.

**Sections.** Your state, in up to 8 groups (0 to 7) of up to 16 sections each (0 to 15). Use one
group for each part of your state that lives and dies alone. `commit` replaces several sections of
one group together: after a power cut you find all the old ones or all the new ones. Two groups are
never changed together. When one group is lost, the others stay. `delete_group` deletes one group.

`commit` and `read_section` need each section in one piece in RAM. For large sections there are two calls
that work in parts:

- `commit_from` takes the sections from a `SectionSource`, which you implement: `len` gives the length of
  a section, `read` its bytes from an offset on. If `len` is `None`, there is nothing to store for that
  section: the whole commit fails with `Unchanged(Io)` before it writes anything. `Some(0)` stores an
  empty section. The result, the errors and the free space are those of
  `commit`. The checksum is made from the bytes that are written, so it always fits them. If `read` gives
  0 before the end, the commit fails with `Unchanged(Io)` and the old state stays. It is never asked for
  more than `len`. Do not change your state before the commit has returned.
- `read_section_parts` gives you a section part by part. It reads the section twice: first it checks all
  of it, then it hands out the parts and checks again. So you never get parts of a section that is damaged in flash. But
  the second reading can fail too, and the result comes last. Each part opens the file again, so use a
  buffer of a few hundred bytes. When the call has returned, or its future was dropped, the buffer holds
  nothing of the section.

Load a state of several sections with `read_section_parts` like this:

1. Start with an empty state. Read the sections one after the other.
2. The function that gets the parts cannot stop the reading. Let it keep its own first error, and ignore
   the parts after it.
3. If the call gave an error, or your function did, drop or reset everything you read, also from the
   sections before. Then start again from the first section, or give up. After `Io` you can try again at
   once. After `Corrupt` it does not help.
4. Act on the state only when every section gave `Ok` on both sides.

**Plain files.** For data that you can check or fetch again. Names have 1 to 24 characters from
`a-z`, `0-9`, `_`, `.` and `-`, and must not end in `.tmp`. A write is atomic, but the content is not
checked when you read it.

### Cleaning up

Do this once at every boot:

1. Call `clean_up`. It removes the temporary files and the unused section copies that a power cut
   left behind. Files with names that the store never makes stay.
2. Read your state.
3. Call `remove_files` with a function that says which plain files your state still names. It
   removes all others. A power cut between writing a file and the commit that names it leaves such
   a file. If you could not read a part of your state, keep the files that can belong to it.

### When a commit fails

| Error | What is stored | What to do |
|---|---|---|
| `Unchanged` | The old state, complete | Read the sections again and go on from them. Do nothing that was to follow the commit |
| `Unknown` | The old state or the new one, complete | Take no more input and restart (`HaltCause::Other`). The boot reads what is there |
| `IndexLost` | The group cannot be read. Nothing was written | Stop using the group. Ask `is_newer`, and tell the owner |

After `Unknown`, do nothing that was to follow the commit. If the new state turns out to be stored,
your boot code must cope with that: `remove_files` deletes files that are no longer named, but a
packet that was to be sent is not sent.

If you drop the future of a commit before it is done (a timeout, a `select`), treat it like `Unknown`: the
old state or the new one is stored, and nobody tells you which.

After a commit that worked, carry out everything that was to follow it, even if one step fails.
Nothing asks for it a second time.

### Other errors

| Error | Meaning | What to do |
|---|---|---|
| `NotFound` | Never written, or deleted | Start with an empty state |
| `Corrupt` | It was written, and it cannot be read | Do not start with an empty state. Ask `is_newer`, and tell the owner |
| `NoSpace` | It does not fit | Keep the old state, or delete files you can spare |
| `Io` | The flash failed or is not in use, or an argument or a `SectionSource` is wrong | You can try a read again at once. If it still fails, try again at the next boot |

When the index of a group cannot be read, `read_section` returns `Corrupt` and `commit` returns
`IndexLost` for that group. Nothing is overwritten. `is_newer` tells the two causes apart:

- `false`: the index is damaged or missing. The group is lost.
- `true`: a newer firmware wrote the index, in a format that this firmware does not know. The state
  is not lost. Reinstall the newer firmware, and it reads the state again.

In both cases only `delete_group` makes the group usable for this firmware, and it deletes the state
for good. The owner alone may choose that. Like `delete_guard`, never call it on your own.

`delete_group` also works on a full volume. After a power cut the group is as it was, or empty. If no
block was free, a cut can also leave the whole group unreadable (`Corrupt`, `IndexLost`), never a
part of it that still reads as good. Call `delete_group` again: it finishes the deletion.

### Free space

| Write | Free blocks (4 KiB) it leaves |
|---|---|
| Commit, first guard record | 4, so that the owner's settings can always be saved |
| Plain file, `write_file` | 11, so that a commit of three sections of up to 4,088 bytes still fits, also the first one of a group |
| Plain file, `write_file_keeping` | 4, and as many more as you ask for with `keep` |
| Guard record that replaces one | Any number. It takes no block |
| The owner's `ext off` | Any number. It takes no block once `/x/` exists |

- The volume has 32 blocks on the nRF52840 and 23 on the nRF54L15. The owner's files are on it too.
- **On the nRF54L15 an extension usually has no room to save.** A node in use had only 6 to 8 free blocks
  there, and the first commit of a group needs at least 9: one for the section, two for the index, two for
  the directory, and the 4 that stay free. It is refused with `NoSpace` then. The nRF52840 on the same test
  bench had 20 free blocks.
- `space` gives the free blocks, all blocks, and how many blocks the sections of a first commit may take
  now (`for_sections`). Ask it before you start on something that needs several commits. The owner's files
  can take the room at any time, so a commit can still be refused.
- `write_file_keeping` is for an extension that counts the room for its next commit itself, with `space`.
  Any other extension should use `write_file`.
- The numbers fit together like this: `for_sections()` is `free` less `reserve` and 4 more blocks (two for
  the index, two for the directory), so a file written with a `keep` of `n + 4` leaves `for_sections()` at
  `n` or more.
- With a `keep` of 0 a file may take all the room there is for commits. They are then refused with
  `NoSpace`, and your state cannot be saved until you delete a file. The owner's 4 blocks stay free.
- A section of more than 64 bytes takes at least one whole block, and so does the index of each
  group. A few large sections need less room than many small ones.
- A commit needs room for a second copy of each section it changes. A commit of more than three
  blocks can be refused when plain files take the room. Delete some of them then.
- Replacing the guard record works even with no free block. It does not work when the flash itself
  fails.

## Building an image

**ESP32-S3: build with your own update key.** The node's OTA mode installs only updates signed with the
key in the running image. An image without a key would install anything from anyone in range. So the
build stops unless `EM_OTA_PUBKEY` is set to the public key of your update key ([ota.md](ota.md)):

```sh
EM_OTA_PUBKEY=<64 hex digits> cargo build --release
```

For a test on the bench, the feature `unsigned-ota` of `fw-esp` builds without a key. Never put such an
image on a node in use.

There is no tool yet that packs your image as a signed `.ota` file. Update your nodes over USB. `cargo
xtask sign` signs only an existing `.ota` file, built with the same key and not a bench image, and only
`cargo xtask build` makes such files, for the images of this repository.

You need a binary project of your own, next to a checkout of `embermesh` and one of `ember-meshcore`.
The whole program is one macro call:

```rust
#![no_std]
#![no_main]

fw_nrf::firmware!(
    fw_nrf::boards::xiao_nrf52840::XiaoNrf52840,
    Repeater,
    MyExt,
    MyExt::blank()
);
```

On the ESP32-S3 it is `fw_esp::firmware!` with a board of `fw_esp::boards`. The last argument is the
extension's value before the start, a constant expression.

**Every byte of the blank must be zero.** It is part of the role's static in `.bss`, which has no room
for a start value. Use an `enum` whose first variant is 0, `None` only where it is all zero bytes, and
set other start values in `early_boot` or `boot`. A blank that breaks the rule fails the build:
`section '.bss.em_role' cannot have non-zero bytes` (or `initializers`). To find the byte, copy the test
`repeater_with_the_probe_blank_is_all_zero` from `em-host/tests/blank_zero.rs`: it prints the offset.

### What the project needs

Cargo reads patches, profiles and flags only from the project it builds, so copy them. Keep the
copies the same as the originals when you update.

| What | From |
|---|---|
| `[patch.crates-io]` and `[profile.release]` (with its `package` tables) | `fw-nrf/Cargo.toml` or `fw-esp/Cargo.toml`, with the paths changed |
| `Cargo.lock`, to start with the tested versions | The same directory |
| `rust-toolchain.toml` | The same directory |
| `.cargo/config.toml` | The same directory, with the paths changed |

Dependencies, besides `embermesh` and `meshcore` (package `ember-meshcore`):

| Chip | Crates |
|---|---|
| nRF | `fw-nrf`, `embassy-executor`, `cortex-m-rt`. For the nRF54L15, `fw-nrf` with `default-features = false` and the feature `nrf54l15` |
| ESP32-S3 | `fw-esp` with the features `ota-ap`, `light-sleep` and `warn-logs`, `embassy-executor`, `esp-hal` |

The macro names the crates after `fw-nrf` and `fw-esp` directly, so each must be a dependency of the project. Use
the versions of `fw-nrf` or `fw-esp`. Do not turn on an uplink or a bridge feature: the build fails.

The build script on the nRF chips writes the memory layout:

```rust
#[path = "../embermesh/fw-nrf/memory_x.rs"]
mod memory_x;

fn main() {
    // The name of the binary, the chip, and where the application starts on this board.
    memory_x::emit(&[("my_repeater", memory_x::Chip::Nrf52, 0x0002_7000)]);
}
```

The table in `fw-nrf/build.rs` has the start address of every board. A wrong one overwrites the
SoftDevice or does not start. On the ESP32-S3 the build script is:

```rust
fn main() {
    println!("cargo:rustc-link-arg=-Tlinkall.x");
    println!("cargo:rustc-link-arg=-Wl,--no-warn-rwx-segments");
}
```

There, the macro also asks for features that your project does not have. This stops the warnings:

```toml
[lints.rust]
unexpected_cfgs = { level = "warn", check-cfg = ['cfg(feature, values("coex-spike", "companion-wifi", "lua-apps", "tdeck-ui"))'] }
```

`cargo xtask build` makes only the images of this repository. Its checks of the image size, the free
RAM and the main stack do not run for yours, so check those yourself.

## The test extension

`cargo xtask build <board> repeater --ext-probe` builds a repeater with a small test extension, for the
XIAO nRF52840, the XIAO nRF54L15 and the XIAO ESP32-S3. `cargo xtask flash` takes the same option. It is
a bench image: it is never released or signed. Do not flash it to a node in use. The source,
`em-app/src/ext_probe.rs`, is also an example that uses every hook.

| Command | What it does |
|---|---|
| `probe` | Shows how often each hook ran, the starts, and the failed starts in a row before this one |
| `probe store` | Shows the stored number, the result of the last commit with the reason if it failed, why the last run ended, and the free blocks |
| `probe env` | Shows what the node lends: time, battery, airtime, signing, the tested generator, packets, and how the last advert or datagram came |
| `probe commit` | Adds one to the stored number and reads it back |
| `probe overlay on`, `probe overlay off` | Turns the node's local adverts off, and gives the setting back |
| `probe send` | Sends one packet to the nodes in range. The only thing it ever sends |
| `probe restart` | Restarts the node |
| `probe secret <text>` | Shows how many characters came. The console echoes `*` for the text |
| `probe crash` | Crashes at once |
| `probe crash-boot <1-5>` | Restarts. That many starts then crash, one after the other |
| `probe hang-boot [1-5]` | The same, but the starts hang, and the watchdog ends each after 30 seconds. Without a number, one start |

The first three also work for a remote admin, the others only on the local console.

The order of `crash-boot` and `hang-boot` is kept in the guard record, so it also works on a full
volume. The node answers before it stores the order. If the write is refused for lack of space, the
node starts normally. After a flash error the order may still be there, and then the starts fail. The
log says what happened.

To test the limits on a board, use `probe crash-boot` or `probe hang-boot`: after 3 the node runs with the extension, and
`probe` shows `failed 3`. After 4 `ext` answers `off until the restart, the node crashed too often`.
After 5 the node is in the fault console; `reboot` there starts it again with the extension.
