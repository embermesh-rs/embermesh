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
| `early_boot` | Before the radio and the role start. Your platform code calls `BootInPlace::early_boot` | Read the guard record, count the boot, write it |
| `boot` | The identity and the owner's settings are loaded | Load your state, work out the overlay |
| `channels` | A group packet arrived | Give the channels with that hash |
| `on_group_data` | A datagram on one of your channels (the first copy; texts are dropped) | Copy it and return. The repeater still forwards the packet |
| `on_node_heard` | An advert with a valid signature | Note the node |
| `allow_forward` | Before a packet is forwarded | Return `false` to refuse it. Change nothing |
| `overlay` | The role needs a setting | Return the settings you override |
| `cli` | A command line arrived, from the console or a remote admin | Answer your own commands. A remote admin gets up to 160 bytes |
| `poll` | Once per step of the role | Work through what you queued |
| `next_wake` | The role plans its sleep | Say when you need `poll` again |
| `next_send`, `on_sent` | After `poll` | Give a packet to send; learn what became of it |
| `persist` | You asked for it in `poll` or `cli` | Write your state |
| `before_halt` | Before a restart or power-off | Write what must not be lost |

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
- `on_node_heard` can carry an old timestamp: anyone can send a recorded advert again.
- Keep your state in a `static`, not on the stack. The stack of the nRF boards is small.

`boot` and `poll` get an `ExtEnv`: the time, the random number generator, the public key, the battery
voltage, the packet counters and the airtime of a packet. `sign_reserved` signs a message with the
node's key, but only a message that starts with the reserved prefix (`RESERVED_SIGN_PREFIX`). There
is no other way to the private key. Do not make long-term keys with the random number generator: it
is the one the firmware uses for delays and nonces.

`before_halt` says why the node halts. `OnRequest` is a restart somebody asked for: `reboot`,
`start dfu`, `start ota`, or your own restart with that cause. `Other` is everything else, such as a
power-off, a low battery, the restart after an update was uploaded, or a phone's request for the
bootloader. After a factory reset (`erase`) no hook runs any more.

### Commands you never get

These lines go straight to the repeater's own commands, with or without a request tag, from the
console and from a remote admin:

- Lines with a secret: `password <pw>`, `set guest.password`, `set ro.password`, `set prv.key`,
  `set bridge.secret`, and the WiFi and MQTT passwords. A mistyped line is not recognised, and you get
  it like any other: do not log or store lines you do not know.
- What the owner needs to get the node back: every line that starts with `reboot`, `clkreboot`,
  `erase`, `start ota`, `stop ota`, `start dfu`, `poweroff` or `shutdown`.
- `ext`, alone or followed by a space and anything else.

## Switching an extension off

The owner has the last word. These commands work on the local console and for a remote admin. The
repeater answers them itself, before your `cli`:

| Command | Effect |
|---|---|
| `ext` | Shows `on`, `off` or `off until the restart` |
| `ext off` | Stops the extension at once, and keeps it off over restarts |
| `ext on` | Lets it start again at the next restart |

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

After a commit that worked, carry out everything that was to follow it, even if one step fails.
Nothing asks for it a second time.

### Other errors

| Error | Meaning | What to do |
|---|---|---|
| `NotFound` | Never written, or deleted | Start with an empty state |
| `Corrupt` | It was written, and it cannot be read | Do not start with an empty state. Ask `is_newer`, and tell the owner |
| `NoSpace` | It does not fit | Keep the old state, or delete files you can spare |
| `Io` | The flash failed or is not in use, or an argument is wrong | Try again at the next boot |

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
| Plain file | 11, so that a commit of three sections of up to 4,088 bytes still fits, also the first one of a group |
| Guard record that replaces one | Any number. It takes no block |
| The owner's `ext off` | Any number. It takes no block once `/x/` exists |

- The volume has 32 blocks on the nRF52840 and 23 on the nRF54L15. The owner's files are on it too.
- A section of more than 64 bytes takes at least one whole block, and so does the index of each
  group. A few large sections need less room than many small ones.
- A commit needs room for a second copy of each section it changes. A commit of more than three
  blocks can be refused when plain files take the room. Delete some of them then.
- Replacing the guard record works even with no free block. It does not work when the flash itself
  fails.
