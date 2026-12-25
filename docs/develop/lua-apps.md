# Lua apps on the T-Deck

How the LilyGo T-Deck runs small Lua programs ("apps"), for whoever adds the next part of it.

The T-Deck's companion image contains the interpreter and opens apps from the microSD card. The bench
image also has test apps built in. What is missing is [below](#what-is-missing). For owners of a
T-Deck and for a first app, see the [user guide](../guides/lua-apps.md).

## The parts

| Where | What |
|---|---|
| `vendor/lua` | Lua 5.4.9 (MIT, Copyright (C) 1994-2026 Lua.org, PUC-Rio), patched for untrusted code. `PATCHES.md` there lists every change |
| `em-lua` | The runtime: memory, timers, drawing, input and stopping. It knows the device only as the trait `Host`, so it runs the same on a PC |
| `em-appkit` | The rules for apps on the card: `APP.CFG`, the hash, approvals, saved data, the numbers and permissions of calls, and the steps from choosing an app to starting it. No I/O; tested on a PC |
| `em-sdstore/src/apps.rs`, `app_data.rs` | Reads apps from the card and saves their data there, in small steps |
| `em-ui/src/app/app_api.rs` | The dispatcher: answers what an app asks the firmware, says when its data is to be saved. Its first table is the [interface for the firmware](#what-the-firmware-has-to-do) |
| `em-ui/src/screens/sendpage.rs` | The page on which the user confirms a message that an app wants to send |
| `em-ui/src/screens/appui.rs` | The pages and dialogs that apps describe |
| `em-app/src/ui_bridge/card_apps.rs` | Messages an app proposed and the user confirmed: sent only while the node's tables still hold exactly the recipient the user saw |
| `em-ui/src/sim_app` | The simulated device for [running an app on a PC](#run-an-app-on-a-pc) |
| `apps` | Sample apps, to copy from |
| `em-ui/src/app/app_page.rs` | The UI's side: the page before an app draws, the page about its end, what waits meanwhile |
| `fw-esp/src/tdeck/apps.rs` | The app's thread and memory on the T-Deck, the time limit, closing |
| `fw-esp/src/tdeck/app_screen.rs` | Pictures, pages, calls and input while an app has the screen |
| `fw-esp/src/tdeck/app_shelf.rs` | The list of apps, the approvals in the flash, and the way from "open" to a start |
| `fw-esp/src/tdeck/app_card.rs` | What apps need from the card, one step at a time between the message history's own work |
| `fw-esp/src/tdeck/input.rs`, `fw-esp/src/pure/close_keys.rs` | The keyboard, and the two keys that close an app |
| `fw-esp/src/tdeck/sound.rs` | The loudspeaker: plays one sequence of notes at a time |
| `fw-esp/src/tdeck/app_volume.rs` | The volume the user has set, and its file in the flash |
| `fw-esp/src/pure/app_*.rs` | The decisions of the six files above, without hardware, tested on a PC |

The firmware features are `lua-apps` (in the companion image) and `lua-bench` (that, and a console with
test apps). A build with `lua-bench` is a bench image: it cannot be signed for a release. The update bench
(`--ota-bench`) is built without apps, because its console presses keys.

## What an app can do

An app is one or more Lua source files. `main.lua` runs first. After that the app lives as long as it
has an input handler, a timer, a page or dialog, a function for new messages, or a request to send
that the user has not answered. Its functions run one at a time.

It has the Lua libraries `string`, `table`, `math`, `utf8` and `coroutine`, and the basic functions
except `load`, `loadfile` and `dofile`. There is no `io`, `os`, `debug` or `package`, no
`string.dump`, no `__gc` and no `<close>`.

| Function | What it does |
|---|---|
| `require(name)` | Runs the app's own file `name.lua` once and returns its value; `a.b` is `a/b.lua` |
| `log(value)` | Writes one value to the log |
| `print(...)` | Writes its arguments to the log, separated by tabs |
| `input.on(fn)` | Calls `fn` for each input (below); `input.on(nil)` ends that |
| `timer.after(ms, fn)` | Calls `fn` once after `ms`; returns the timer's id |
| `timer.every(ms, fn)` | Calls `fn` every `ms`; returns the timer's id |
| `timer.cancel(id)` | Ends a timer; returns whether there was one |
| `timer.now()` | Milliseconds since some moment |
| `gfx.clear(color)` | Fills the picture |
| `gfx.rect(x, y, w, h, color)` | Fills a rectangle |
| `gfx.blit(x, y, w, h, pixels [, key])` | Draws a sprite: a string of two bytes per pixel, high byte first; pixels of the colour `key` are left out |
| `gfx.text(x, y, text, color)` | Draws a line of UTF-8 text in the UI's font, `x`, `y` at its top left |
| `gfx.present([full])` | Shows what has changed, or everything; returns the number of pixels sent |

The picture is 320 by 240 pixels. Colours are RGB565 numbers, such as `0xF800` for red. Nothing is
seen before `gfx.present`. What lies outside the picture is cut off.

The input handler is called as `fn("key", char)`, `fn("ball", dx, dy)`, `fn("click")` or
`fn("touch", x, y, phase)` with the phase `"down"`, `"move"` or `"up"`.

```lua
local n = 0
local function draw()
  gfx.clear(0)
  gfx.text(8, 8, "Clicks: " .. n, 0xFFFF)
  gfx.present()
end
input.on(function(kind)
  if kind == "click" then n = n + 1 draw() end
end)
draw()
```

### Asking the firmware

These functions ask the firmware, which decides for each call whether the app may. The simulator
answers them with the same code.

| Function | What it does |
|---|---|
| `API` | A number, 2 now. It grows by one with every function or permission that is added |
| `ui.page{items=, back=}` | Shows a page of items made by the four functions below. `back` is called when the user goes back |
| `ui.label{text=, style=}` | A text; `style` is `"normal"`, `"small"` or `"bold"` |
| `ui.field{id=, text=, max=, on_enter=}` | A line to type in |
| `ui.button{text=, on_click=}` | A button |
| `ui.list{items=, on_pick=}` | A list of strings; `on_pick(i)` gets the row |
| `ui.dialog{text=, buttons=, on_pick=}` | Asks something over the page or picture; `on_pick(i)` gets the button |
| `ui.value(id)` | The text in a field |
| `ui.close()` | Ends the app |
| `store.get(key)`, `store.set(key, value)` | Reads and writes the app's saved data; the value nil removes it |
| `store.keys()`, `store.saved()` | The keys; whether everything is on the card |
| `assets.read(name [, offset [, len]])` | Part of a file in the app's folder |
| `node.info()` | A table about the node, without keys, PIN or position |
| `contacts.list([from])` | Some contacts, and the `from` for the next ones or nil |
| `channels.list()` | The channels |
| `messages.list(chat [, before])` | Some messages of a chat, the oldest first |
| `messages.since([id])` | New messages, the `id` for the next call, and whether some are lost |
| `messages.on(fn)` | Calls `fn()` when there are new messages; `messages.on(nil)` ends that |
| `send.ask{chat=, text=, done=}` | Asks the user to send a message. `done` gets `"sent"`, `"failed"`, `"cancelled"` or `"timeout"` |
| `location.get()` | Where the device is, from its GPS: a table with `on`, `fix`, `sats`, `lat`, `lon`, `age` (below) |
| `sound.play(notes)` | Plays a list of notes `{hz, ms}` in place of what plays (below) |
| `sound.stop()` | Ends what plays |

- Without permission, or with a wrong argument, a call is an error. If it did not work for another
  reason it returns nil and a word: `"not found"`, `"too big"`, `"full"`, `"busy"`, `"no card"`,
  `"off"`, `"unsupported"`, `"failed"`, `"text"` (it cannot be sent as it is) or `"wait"`.
- Arguments are nil, booleans, whole numbers, strings, and tables of these, up to 8 KiB together:
  more is `nil, "too big"`. A table is a list without holes or has only strings as keys, and a
  metatable has no effect on it.
- `node.info()` never has the position; `location.get()` does, and only with the permission `location`.
- `node.info()` has `name`, `battery` (percent; nil on USB), `battery_mv`, `charging`, `time` (Unix time),
  `uptime` (seconds) and `radio`, a table with `state` (`"starting"`, `"ok"`, `"tx off"`, `"fault"`),
  `freq_khz`, `bw_hz`, `sf`, `cr` and `tx_dbm`. What is not known is nil.
- The values of `store` are strings. `true` from `store.set` means that the firmware has the value in
  its memory, not that it is on the card: only `store.saved()` tells that. An app gets no word when it
  is closed, so call `store.set` as soon as there is something to keep. The firmware writes to the card
  when nothing has changed for 2 seconds, at the latest after 10, and when the app ends, however it
  ends. A power cut loses what is not written yet. The save waits while a backup is written or the free
  space is counted, and has 30 seconds from when the card begins with it. After one that failed the
  next try is 10 seconds later. When an app ends and its last changes cannot be saved, the user reads
  "Last changes not saved". Without the card `store` goes on in memory, and all of it is lost when the
  app ends before that card is back. Another card does not count: nothing of this run is written there.
  When the saved data is damaged every function of `store` returns `nil, "failed"`, and the data stays
  as it is.
- `store.set` waits a little when an app calls it all the time: it may move about 1 MB in a second,
  where each call counts as the size of all saved data and 4 KiB.
- `ui.page` and `ui.dialog` wait too: together an app may call them 10 times in a second, and 3 times at
  once. A call that is refused counts as well.
- A page has at most 30 items and 200 rows in all its lists together, 100 in one. More is `nil, "too
  big"`; without memory for a page it is `nil, "full"`.
- `gfx.present()` returns 0 while the screen is dark. Stop the timers of a game then; the picture comes
  back by itself. Input that lights the screen does not reach the app.
- `assets.read` gives `"busy"` when the card takes longer than 2 seconds. It waits when an app reads all
  the time: each call counts as 20 ms and 2 more for each KiB it asks for, and 60 ms of that may be used
  at once. So 16 KiB at a time are the fastest, about 300 KiB in a second. Such waits count as the app's
  own time.
- The last of `ui.page` and `gfx.present` has the screen; `gfx.present` also ends a dialog. After a
  page the first picture is sent whole. What the user did on an earlier page is not reported.
- `ui.label` and the like change the table they get and return it. Give each its own.

An app has no function for the radio, settings, other files or the network. It **cannot send
anything**, only ask the user to.

### Contacts, channels and messages

| Function | Permission | Result |
|---|---|---|
| `contacts.list([from])` | `contacts` | A list of at most 32, and the `from` for the next ones, or nil after the last |
| `channels.list()` | `channels` | A list of all |
| `messages.list(chat [, before])` | `messages.read` | The last 8 of a chat, or the last 8 before the id `before`; the oldest first |
| `messages.since([id])` | `messages.read` | At most 8 of all chats after `id`, the oldest first; the `id` for the next call; whether some are lost |
| `messages.on(fn)` | `messages.read` | true |

- A chat is a string: `"@"` and 12 hex digits for a contact, `"#"` and the number for a channel. The
  digits are the first 6 bytes of the contact's public key. An app gets no more of a key, and nothing of
  a channel's secret.
- A contact has `chat`, `name`, `kind` (`"companion"`, `"repeater"`, `"room"`, `"sensor"`, `"unknown"`),
  `heard` (seconds ago, or nil), `hops` (0 is direct; nil when not known) and `can_chat`. The pages go by
  `chat`, so a contact is on exactly one of them although the device sorts its list anew all the time.
  Go on until `from` is nil, then sort by `heard` if you need that.
- A channel has `chat` and `name`.
- A message has `id`, `chat`, `from` (a name; `""` for the user's own), `out` (whether it is the user's
  own), `time` (Unix time, from the sender's clock), `text` and `state` (`"sending"`, `"sent"`, `"acked"`
  or `"failed"`; nil when it came in). Names and texts are whatever somebody sent.
- Ids grow with every message of any chat. They are good until the device restarts, so do not store
  them. An id that no message has is no error: one that is too high counts as the newest. After one that
  is too low `messages.since` begins with the oldest message there is, and says that some are lost. The
  device keeps the last 1,000 messages.
- To read back, pass the `id` of the first message you have as `before`, until the list is empty. A chat
  that does not exist has an empty list too.
- `messages.since()` without an id gives an empty list and the id of the newest message. To follow new
  ones, call `messages.on` first and then `messages.since`; in the function call `messages.since` until
  the list is empty. Several messages may give one call of `fn`. There is one also for a message that was
  sent from this device, and none when the `state` of one changes.
- Reading does not mark anything as read.
- `contacts.list`, `channels.list`, `messages.list`, `messages.since` and `send.ask` wait when an app calls
  them all the time: together 20 times in a second, and 4 times at once.

### Where the device is

`location.get()` needs the permission `location` and has no arguments. It reads the GPS receiver's
state that the UI already has. The node rebuilds that about once a second, and at once when the GPS is
switched on or off or its module is found or lost, so a switch-off reaches an app within the next
exchange of the node with the UI, normally well under a second. `location.get` switches nothing on. An
app cannot turn the GPS on or off.

```lua
local p, why = location.get()
-- p = { on = true, fix = true, sats = 9, lat = 48117300, lon = 11516667, age = 12 }
```

| Field | Meaning |
|---|---|
| `on` | The receiver is switched on: by the switch in Settings or the console's `gps on`, or for one window by `gps once` |
| `fix` | Its last solution is a satellite fix. False when it is off |
| `sats` | Satellites used in the last solution. 0 when it is off |
| `lat`, `lon` | The position in millionths of a degree, exact: latitude north and longitude east are positive |
| `age` | Whole seconds since that position was measured |

- `lat`, `lon` and `age` are all there or all nil. They are nil **while the GPS is off**, although the
  receiver keeps its last position: whoever switches the GPS off does not expect an app to read the last
  place. They are nil too before the first position since the device started.
- With the GPS on and no fix at the moment (`fix` false) the last position is given, with its growing
  `age`, until a new fix replaces it.
- A device without a GPS (or an image of another board) returns `nil, "not found"`. An app that was
  not allowed `location` gets an error, as for any other call.
- `age` is counted on a clock of 32 bits in milliseconds, which wraps after 49.7 days. A position
  older than that reads as a younger one. The age is 0 where the position is newer than the clock the
  app was served with, by at most a minute; any other difference counts as an age, up to 49.7 days
  less that minute.
- The position is exact, and it is the device's, which is usually its user's. Any app with `location`
  can keep a track of it with `store`, which is written to the card; the approval page has the line
  "See exactly where you are, or were last." and no line in colour for that. An app that may also
  `messages.send` can offer a message that contains it, which the page says in colour ("A message it
  offers can contain where you are."), and one with `background` as well gets "It can record where you
  go while it runs." `node.info()` never has the position.

### Sounds

`sound.play` and `sound.stop` need the permission `sound`. A sequence is a list of notes, each a list of
a pitch in Hz and a length in milliseconds. The pitch 0 is a pause.

```lua
sound.play({ { 660, 120 }, { 0, 40 }, { 880, 200 } })
```

| Limit | Value |
|---|---|
| Notes in a sequence | 1 to 32 |
| Pitch | 100 to 4,000 Hz, or 0 for a pause. Whole numbers |
| Length of a note | 10 to 2,000 ms |
| Length of a sequence | 10,000 ms |

- Anything else is an error ("bad argument"), and what plays goes on. A table too large for any call is
  `nil, "too big"`.
- Both return true at once. `sound.play` does not wait for the end, and nothing says when that is: use a
  timer. A new sequence takes the place of the one that plays; they are not queued.
- **Sound must never be the only signal.** The user may have set the volume to Off or to a level that is
  not heard, and may not hear at all. The device plays nothing either when it has no memory for it at that
  moment. An app is told none of this: `sound.play` returns true all the same. Show on the screen
  whatever a sound says.
- `sound.play` waits when an app calls it all the time: it may be called 10 times in a second, and 3 times
  at once. A call that is refused counts too. The wait counts as the app's own time. Put a melody in one
  sequence instead. `sound.stop` never waits.
- The sound ends with the app, however the app ends. So an app that plays a last note has to wait for it,
  with a timer, before it calls `ui.close()` or comes to its end.
- A dark screen does not end it, nor does the page that asks about a message.
- The user sets the volume in Settings, Sound. An app cannot read or change it.

### Asking to send a message

`send.ask{chat=, text=, done=}` needs the permission `messages.send`. It returns true when the user is
asked, which is on a page of the device with the text, the receiver and the buttons "Cancel" and "Send".
The app cannot draw there, press a button or change the text any more.

| `done` gets | When |
|---|---|
| `"sent"` | The user pressed "Send" and the radio has the message, or will send it soon. Whether it arrived is in the message's `state` |
| `"failed"` | The user pressed "Send" but it did not go out, or the receiver changed meanwhile |
| `"cancelled"` | The user pressed "Cancel" |
| `"timeout"` | Nobody answered for 60 seconds |

When the user is not asked, `send.ask` returns nil and a word, and `done` is not called:

| Word | Why |
|---|---|
| `"wait"` | Less than 5 seconds since `"cancelled"`, `"timeout"`, `"not found"`, or a `"failed"` because the receiver changed |
| `"off"` | Three times in a row `"cancelled"`, `"timeout"`, or `"failed"` because the receiver changed: not until the app is opened again. Or the radio cannot send now |
| `"busy"` | The last request has no answer yet. `done` is the place to ask again |
| `"text"` | The device cannot show the text exactly as it is: it is empty, starts or ends with a space or a line break, has two spaces in a row or one beside a line break, or a character the font does not have, such as most emoji |
| `"too big"` | More than 160 bytes, in a channel less the length of the node's name and 2, or more than 5 lines on the page |
| `"not found"` | There is no such chat, or nobody can chat there, such as with a repeater or a room server |

- While the user is asked, the app stands still: no input, no timers, no other function. `gfx.present()`
  returns 0. After that `done` comes first, and the whole picture is sent again by itself.
- When the app ends meanwhile, nothing is sent, unless the user has already pressed "Send".
- An app that may read and send could hide something it has read in the wording of a harmless message.
  The user sees each message, but not that. The two permissions together deserve trust.

## What the firmware has to do

The dispatcher, `AppApi`, has no thread and no hardware. The table at the start of
`em-ui/src/app/app_api.rs` says what the firmware calls and when. This is its part for messages:

| When | Call | Then |
|---|---|---|
| A call was answered | `AppApi::take_prompt` | A draft: hold the app back, open the page with `Ui::prompt_open` |
| The page is painted on the lit panel, and `Ui::prompt_unseen` | `Ui::prompt_seen` | Input counts from 1.5 seconds later |
| Input, while `Ui::prompt_active` | `Ui::prompt_input` | Nothing of it goes to the app or its page |
| Input that waited before it was handled | `Ui::prompt_ignore` | It counts for nothing and starts the quiet time anew |
| In every turn, and at `Ui::prompt_deadline` | `Ui::prompt_poll` | An end: `AppApi::prompt_ended` |
| The page has ended | `AppApi::prompt_ended` | Let the app go on, with the events `Redraw` and `Answer` with that code |
| The node has changed | `AppApi::news` | True: the event `News` |
| The app has ended, however that was | `AppApi::end`, `Ui::prompt_drop` | |

For sound it calls `AppApi::take_sound` after each answer, asks once more whether the app has to be closed,
and gives the command to the driver; a `Play` of an app that has to be closed is dropped. At the end of an
app it sets the app's stop flag first, then drops what is left to play, then silences the driver, and
then deletes the app. Closing goes on also when the driver does not say that it is silent. A loudspeaker
that has failed once stays off until the next restart; "App volume" in Settings is grey then.

More on messages:

- To hold the app back: no event and no timer that is due gets to it. A finger that is down is lifted for
  it (`AppUi::let_go`, and an `Up` in its queue). Calls are still served, and `gfx.present` is answered as
  on a dark screen, with 0 pixels after 20 ms.
- `News` and `Answer` have a place outside the queue of events, which can be full.
- Before each input the firmware asks again whether the app has to be closed. A click of the trackball
  counts when it ends, because holding it closes the app and must not press "Send" first.
- The permissions are those of the user's approval. `AppApi` checks them before it looks at the request
  or at the node.

### An app in the background

An app with `background` goes on after the user left it, one app at a time, until it is closed, it ends,
or the device needs its memory. The same thread goes on with the same memory; it loses the screen, the
input, the loudspeaker and most of its time.

| What | In the background |
|---|---|
| `gfx.present` | Shows nothing and returns 0. When the user is back the picture is sent again |
| `ui.page`, `ui.dialog`, `ui.value` | Work, and are on the screen when the user is back |
| `send.ask`, `sound.play` | `nil, "busy"`. Leaving ends what plays |
| `store`, `node`, `contacts`, `channels`, `messages`, `location` | Work, `messages.on` too |
| `assets.read` | Works, and counts 10 times as much against its rate: 4 KiB every 0.28 seconds. That wait is a rest, as the one before each call |
| Timers and functions | One begins at most every second, after a rest of 9 times what the last one worked. The limit of 5 seconds stays |
| Each call and each picture | Takes 100 ms. That does not count towards the 5 seconds, but towards the 60 seconds in all: a function with some 600 calls ends the app |
| Input | None, and nothing the user did right before leaving |
| Saving `store` | At most every 5 minutes; also when the user leaves, comes back, at the end and before a restart. A power cut can lose the last 5 minutes |

So the app has at most a tenth of the time, and at most 10 calls and pictures a second. The rests that the
device puts before its calls are not part of what a function worked; what the device then does for the call
is. Functions of an app that always has something to do begin:

| One function | The next begins after |
|---|---|
| Works 20 ms, 1 call | 1 second |
| Works 20 ms, 10 calls | 1.2 seconds |
| Works 20 ms, 100 calls | 10.2 seconds |
| Works 500 ms, no call | 5 seconds |

The user leaves an app

- with a press of the trackball that lasts 0.8 to 2 seconds;
- with Bksp on a page without `back`, or when the app shows nothing, where it closes another app;
- with the box "Leave" at the top of a page.

For every app a page of the device comes up once the trackball is held for 0.8 seconds: "Let go to leave",
or "Keep holding to close" for an app that would not go on. It also comes over the notice before a
full-screen app, which goes on after it. Letting go returns to such an app. Letting go leaves an app only
while the page that says so is up, and not when the screen has gone dark under the press. In an app that can
be left, a click counts when the trackball is let go, and not after 0.8 seconds. So it does in every app on
the page about a message, and only when that page was up during the whole press: there no page about the
trackball comes and the app cannot be left. Holding for 2 seconds closes the app there too, and sends
nothing.

Shift+$ and Alt+Backspace close an app and never leave it. They act only while an app has the screen: in the
background these keys belong to the UI, and a Backspace in a text field is never looked at. There the
trackball, held for 2 seconds on any screen, closes the app, and so do the box "Close" and X on its row.

While an app is in the background the status bar has the mark `APP`; a tap on it brings the app back. The
app is the first row of the Apps list. Its approval and its data cannot be changed until it is closed.
Opening it brings it back, whatever the card has by now. Opening another app asks first; the first app is
closed, and has saved, right before the other one starts. It also ends when the WiFi is turned on, or when
the device needs a decision about an update, or when a phone is being paired. A line at the top says so, on a dark screen as soon as it is
lit, and the row of the app keeps the reason until it is opened again.

For the firmware, in this order:

| When | Do |
|---|---|
| The trackball goes down, is still down, is let go | `Press::begin`, `held` (by `next_ms`), `release` in `em-ui/src/app/back_rules.rs`, each with `Ui::app_sight` |
| They say `Held::Notice` | `Ui::app_held`; `Ui::app_hold_over` when the trackball is let go, and then the event `Redraw` |
| The user leaves: `Held::Leave`, or `Outcome::Leave` of `AppUi` | `Ui::app_leave`, which does all of it in the one right order, with what the device adds (`LeftApp`) |
| `AppCmd::Show` | Refused for an app that is to end. `AppUi::returned`, `Ui::app_returned`; once that page is on the panel `AppApi::set_background(false)`, and the event `Redraw` |
| The app ends, wherever it is | `AppApi::end`, save, `Ui::app_ended` with its run; only then may another app load its data |
| A restart comes | `AppApi::save_now` and wait for `AppApi::is_saved` for as long as that is possible, or end the app and wait until it is over. The T-Deck does the second, for an app in front too |

`Show` and `Close` name one run of an app (`AppRun`). What was meant for another run is refused.

On the T-Deck the UI task does all of that (`fw-esp/src/tdeck/app_screen.rs`): `turn` for an app that has the
screen, `look_after` for one in the background, which it calls in every turn of its loop and at least once a
second, also with a dark screen. The tasks that watch the trackball and the keyboard only say what has
happened, and go by what the UI task has last said is before the user (`apps::see`). The app's own thread
keeps the times in the table above, in sleeps of at most 100 ms, so the UI task has at most ten calls a
second to answer. The rules without hardware are in `fw-esp/src/pure/app_back.rs`.

Before any restart or power-off that the node does in an orderly way (from the UI, the CLI, a phone or an
update, or because the battery is low) the app is closed and its data saved. That shares the 4 seconds that
the card has then with the message history and the contacts, which come first. No app opens any more from then on, and nothing starts the app again.

## Limits

| Limit | Value |
|---|---|
| Apps at a time | One, in front or in the background |
| Memory | One block of PSRAM per app for its sources and data: 256 KiB, or what the app asks for up to 1 MiB. The sources must leave 48 KiB. The picture is extra |
| Time | `main.lua` or a handler must come back within 5 seconds. Time the firmware's main thread takes does not count, up to 60 seconds in all |
| C stack | 24 KiB of internal memory, taken when the app opens and given back when it ends. If there is no such piece the app does not open, and a page says so. Nesting too deep is the error "C stack overflow" |
| Timers | 16 |
| Log | 1 KiB waits to be read; older text is dropped and counted |
| WiFi | Not together with an app. Turning the WiFi on closes the app; with it on, none opens |

A page or dialog has limits of its own. Beyond one of them the call returns `nil, "too big"` and
nothing is shown. An `id` that breaks its limit, a `max` of 0 and a dialog without buttons raise an
error instead.

| Limit | Value |
|---|---|
| Items on a page | 30 |
| Label text | 200 characters |
| Field `max` | 1 to 64, default 64. The field's text has at most `max` characters |
| Button text | 40 characters |
| Rows in a list | 100, each at most 40 characters |
| Rows in all lists of a page | 200 |
| `id` | 1 to 32 bytes, used once on the page |
| Dialog text | 200 characters |
| Dialog buttons | 1 to 3, each 1 to 16 characters |

Holding the trackball for 2 seconds closes any app, whatever it does. So do Shift+$, and Alt+Backspace on
newer keyboards (firmware of June 2025 or later). The firmware takes these keys before the app: Shift+$, the
byte 4, never comes as an event, and Alt+Backspace comes as nothing. An older keyboard sends a plain
Backspace for Alt+Backspace, and the app gets that. An app with `background` can also be left
([above](#an-app-in-the-background)). Bksp closes one without it that shows
nothing and may not use the whole screen, such as one that only waits for messages. For 0.7 seconds after
the page that asks about a message, Bksp does nothing in any app: a second press there is not meant for
the app. The device also closes one when
it has to show something that cannot wait, such as an update to decide on, and when a phone is being
paired, because the user may need the PIN. A page then says why.

An app gets input only while the user sees its picture. After it ends the UI ignores input for 1.5
seconds, because the user may still be typing into the app.

An app that may use the screen has all of it, the top bar too. So it can imitate a page of the
device, one that asks for a PIN for example. The text of the permission must say so.

## Files on the card

An app is a folder in `APPS` at the root of the card. The folder's name is the app's id:

| File | What it is |
|---|---|
| `APPS/<ID>/APP.CFG` | Required. The id, name, version, permissions and memory, one `key=value` per line; see `em-appkit/src/cfg.rs` |
| `APPS/<ID>/MAIN.LUA` | Required. Runs first |
| `APPS/<ID>/<NAME>.LUA` | Further sources, for `require` |
| `APPS/<ID>/<other>` | Assets, for `assets.read` |

An id and the name of a source have 1 to 8 of `A-Z`, `0-9`, `_` and `-`, and start with a letter or
digit. An asset may also have an extension of up to 3 of these. Folders inside an app, hidden files
and long names are passed over.

| Limit | Value |
|---|---|
| Entries looked at in `APPS` | 256 |
| Entries in an app's folder | 128 |
| Sources | 32 files; with `APP.CFG`, 256 KiB together |
| `APP.CFG` | 1 KiB |
| An asset | 1 MiB |
| Saved data | 64 KiB per app: 256 entries, a key of up to 32 bytes, a value of up to 4 KiB |

These files are not encrypted, and anyone with the card can change them. So the user's approval holds
for a hash of `APP.CFG` and all sources. It does not cover the assets.

What an app saves is encrypted. It is in the node's own folder, beside the message history, as
`EMBER/<folder>/<ID>.AP0` and `<ID>.AP1`. The two are written in turns, so a power cut during a save
leaves the older one. The key comes from the folder's key and the app's id, so neither another node nor
another app can read the data. The format and the rules for damaged files are in
`em-sdstore/src/app_data.rs`.

The message history comes first. When the card fails while it does something for an app, the store is
closed and opened again, and no message can be written in between. So a list of apps that could not be
read is read again only when the user opens the Apps section, or with another card. And after two such
failures in one run, an app gets nothing more from the card: `assets.read` returns `nil, "failed"`, and
what the app saves stays in memory and is lost at its end.

## Run an app on a PC

One command opens an app from its folder, does what a user would do, and writes what the screen showed:

```sh
cargo run -p em-ui --features sim --example run_app -- apps/NOTES /tmp/notes \
  click "type Buy milk" enter "shot list" "down 1" click "shot note"
```

The first argument is the folder, named as on the card, the second one a directory for the pictures.
The rest is what happens, one step each, 100 ms apart:

| Step | What it does |
|---|---|
| `up`, `down`, `left`, `right`, or with a number: `"down 3"` | Turns the trackball |
| `click`, `enter`, `bksp` | Presses it, or a key |
| `"type TEXT"` | Types |
| `"tap X Y"` | Touches the screen |
| `cancel`, `send` | Answers the page that asks whether to send a message, as soon as that takes it |
| `"message CHAT TEXT"` | A message comes in. The chats are those of a made-up node: `#0` to `#3`, and `@025806112209` is one of its contacts |
| `"gps off"`, `"gps nofix"`, `"gps cold"`, `"gps LAT LON"` | The made-up GPS is switched off; is on and searching, keeping its last position; is on and never had a position; or has a fix at that place in degrees, as `"gps 48.1173 11.5167"`. It starts with a fix at a sample place, 12 seconds old whenever the app asks |
| `"wait MS"` | Lets time pass. A dialog ignores the first 400 ms, and after a minute the screen is dark |
| `"shot NAME"` | Writes `NAME.png` and, three times as large, `NAME@3x.png` |
| `"card out"`, `"card in"` | Takes the card out, puts it back |
| `hold` | Holds the trackball for 2 seconds, which closes the app. So does the end of the steps |
| `shift+$`, `alt+bksp` | One of the two keys that close the app that has the screen |
| `"press MS"`, or `press` and later `release` | Holds the trackball for so long, from 200 ms |
| `leave`, `return` | Leaves an app that may run in the background, as `"press 1000"`; taps on the mark `APP`, 1.5 seconds later |
| `"wifi on"` | Switches the WiFi on, which ends the app |

An app in the background goes on while the steps act on the UI. Further apps are put on the card with
`+<folder>` before or between the steps; the user has allowed them already, and opens them from the Apps
list.

What the app plays is printed, not heard: the notes of each `sound.play`, and each `sound.stop`, with the
time since the start. The last picture, or the page about an error, is `end.png`. The app's output and its
end are printed.
What it saves is in the same directory as `<ID>.DAT`, not encrypted, and the next run finds it.

The folder is checked with the rules and limits of the card, goes through the same steps to its start,
and gets the permissions it asks for. The interpreter, the dispatcher, the pages and the font are those
of the device. These things are different:

- The clock moves only while the app waits. An app that would be too slow for the device is not
  noticed, except one that runs for 10 seconds.
- Values take more memory with 64 bits, so an app runs out of it sooner than on the device.
- The node is made up. What the user confirms goes to nobody; which chats it was for is printed.
- The card is a folder. `em-sdstore`, which reads the real one, has tests of its own.

### The sample apps

| App | What it shows |
|---|---|
| `apps/SNAKE` | The whole screen: drawing only what changes, a timer, waiting while the screen is dark, a best score in `store` |
| `apps/NOTES` | Ready-made pages without any permission: a list, a field, dialogs, `back`, and what to say when something did not work |
| `apps/REPLY` | Reading messages and asking to send one: following new messages, texts in `store`, and what each answer of `send.ask` means |

### Tests and tools

The tests in `em-ui/src/sim_app/tests.rs` play the samples with `em_ui::sim_app::device::play`.
`em_lua::std_run` runs an app without a device around it and with every limit adjustable; the tests in
`em-lua/tests` show how. Its `run_serving` answers the app's calls to the firmware from a list.

All screens of the UI, with those around an app, are written by `render_all`:

```sh
cargo run -p em-ui --features sim --example render_all -- /tmp/screens
```

A new function that asks the firmware needs its number in `em-appkit/src/call.rs`, a line in the
table at the end of `em-lua/csrc/api.c` and an arm in `AppApi::dispatch`
(`em-ui/src/app/app_api.rs`). What each request and reply holds is described at
`em_lua::host::Host::call`, the bytes in `em-appkit/src/value.rs`.

After a change to the C code run the fuzzer too, in both modes and widths
(`em-lua/fuzz/run.sh` explains how).

## Run the bench image

The bench image runs hostile test apps from its USB console. Never flash it to a node in use, and
take a backup first; see [flashing](../flashing.md).

```sh
cargo xtask build lilygo-tdeck companion --lua-bench
cargo xtask flash lilygo-tdeck companion --lua-bench --serial <MAC>
```

`flash` uses the image that is there, so build first or add `--build`.

**This image never transmits**: the radio's port refuses every frame (`em-radio/tx-lock`). So the page
that asks about an app's message can be answered with "Send", and everything runs up to the radio. The
node itself takes its radio for ready, or the page would not come: it needs a radio preset. It then
shows the message as sent, and keeps it in its history. `get radio.active` counts the refused frames
(`tx_blocked`), the log says at the start that the image does not transmit, `lua stat` says so too, and
the names of apps on the screen begin with "TX off". In an image without the lock no `lua` line gives an
input while the user is asked.

| Console line | What it does |
|---|---|
| `lua list` | Lists the test apps (`fw-esp/src/tdeck/app_scripts`) |
| `lua open <app> [KiB]` | Opens one, with everything allowed |
| `lua deny <app>` | Opens one with nothing allowed |
| `lua hold` | Closes the app, in the background too, as holding the trackball does. The keys that close an app cannot be sent from here. Once Backspace was pressed in an app, the log says whether the keyboard has the mode that Alt+Backspace needs (`keyboard raw mode`) |
| `lua key <c>`, `lua click`, `lua ball <dx> <dy>`, `lua touch <x> <y>` | An input |
| `lua kill <app or all> <n>` | Opens an app and deletes its thread at a random moment, `n` times |
| `lua keys` | How many keys went to the app, to the UI and to nobody |
| `lua stat`, `lua reset` | Memory and stack figures; starts the counts anew |
| `lua check` | How long one look takes whether the contacts and channels still say what the page that asks shows, as they are and as for 350 contacts |
| `lua sound play <Hz> <ms> <level> [watch or stall]` | Plays one tone at level 0 (off) to 3; the level stays set. The log says whether the hardware was idle at the end, the clock dividers of the I2S while it played, and the free internal memory before, during and after. `watch` also says when the hardware ended the tone; so does `stall`, which holds up the main thread until then |
| `lua sound seq <level> <Hz>:<ms> ... [watch or stall]` | Plays a sequence, and says the same of each tone; 0 Hz is a pause |
| `lua sound cut <count>` | Plays a tone and silences it at a random point, that many times: how often the DMA channel came to rest, the longest time that took, and the free internal memory before and after (while no app is open) |
| `lua sound stop`, `lua sound stat` | Stops it and logs how long that took (while no app is open); the state of the sound hardware |
| `lua times` | The longest times since the last call: the main thread's turn, hashing, loading, a call, a save, a page |

These apps ask to send, always to the first channel:

| App | What it is for |
|---|---|
| `ask` | A page with a button that asks. Prints the answer, and how often its timer ran meanwhile: 0 |
| `askpic` | Asks over its picture at a click or a key, and goes on drawing: 0 pixels each |
| `askloop`, `askend` | Asks, and then never comes back or fails: the page goes, and nothing is sent |
| `askagain` | Asks again all the time: `"wait"`, and `"off"` after three refusals |

To press "Send": `lua ball 1 0` two seconds after the page came, and `lua click` a second later; or
`lua touch 240 208`, which taps the button as a finger does. `news` shows nothing and prints how
many new messages there are.

The built-in apps do not get `background`: they have no row in the list of apps. Test it with an app from the
card.

A new test app is a file in `app_scripts` and its name in the list in `app_bench.rs`.

## What is missing

**Tests on a device.** Opening apps from the card, approving them, saving their data, and the page that
asks before a message is sent, `location.get`, sounds played by an app, the two keys that close an
app, and apps in the background, are tested on a PC only.
The permissions the firmware grants are `SERVED` in `fw-esp/src/tdeck/app_shelf.rs`; an app that asks for another one shows
as one that needs a newer firmware. An app that asks
for `location`, `background` or `sound` must say `api=2` or higher; with `api=1` its `APP.CFG` is broken.

`em_lua::host::Host` has no function that sends, on purpose; an operation of `Host::call` may only ask.
After a restart no message of an app can be retried or resent, because the card keeps only that an app
proposed it, not who the user confirmed.
