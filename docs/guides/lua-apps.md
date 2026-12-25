# Lua apps on the T-Deck

The LilyGo T-Deck can open small programs, called apps, from its microSD card. An app is written in
the Lua language. It runs on the device, one at a time, and only after you allow it.

This page has two parts. [Using apps](#using-apps) is for the owner of a T-Deck.
[Write your first app](#write-your-first-app) is for someone who wants to make one. The full
description of what an app can call is in [Lua apps on the T-Deck](../develop/lua-apps.md).

Apps are new on the T-Deck. Expect bugs.

## Using apps

### Copy an app to the card

1. Put the card in a card reader on a PC. The card must be FAT32, as the T-Deck's other card
   features need.
2. Make a folder named `APPS` at the top of the card, if it is not there yet.
3. Copy the whole app folder into `APPS`. The folder's name is the app's id, in capitals, up to 8
   letters, digits, `_` or `-`.
4. Put the card back in the T-Deck.

An app folder holds at least two files:

```text
APPS/
  SNAKE/
    APP.CFG
    MAIN.LUA
```

`APP.CFG` says what the app is and what it asks for. `MAIN.LUA` is the program. Some apps have more
`.LUA` files and data files such as pictures. Copy them all. Do not delete the `EMBER` folder on the
card: it holds the node's own data.

The repository has three sample apps in the `apps` folder:

| Folder | App | What it is |
|---|---|---|
| `apps/SNAKE` | Snake | A game. Uses the whole screen |
| `apps/NOTES` | Notes | A list of short notes. Asks for no permission |
| `apps/REPLY` | Quick replies | Reads your messages and offers a reply. Asks to read and to offer messages |

Copy a folder from `apps` into `APPS` on the card, for example `apps/SNAKE` to `APPS/SNAKE`.

### Open an app

1. On the T-Deck, open Apps. The apps on the card are listed there, with the built-in entries.
2. Move to the app and press Enter. The row says "Not allowed yet", "Allowed" or "Changed since you
   allowed it".
3. A new app first shows "Checking the app...". Then it asks if you allow it (next section).
4. An app that uses the whole screen shows "Opening..." for a moment and then takes the screen.

To read about an app before you open it, press D on its row, or tap the "i" on the row. That is the
details page.

The T-Deck runs one app at a time. If you left one that still runs, opening another asks "Another app is
running": "Close and open" closes the first and saves its data. If you are typing a message or a sheet is open, the app does not
open and you read "App not opened" and "Finish or close this first."

### The permission question

A new app, or an app whose files changed, asks first. The page is called "Allow app?" and has
two pages: "1 of 2" and "2 of 2". Cancel is the button that is lit when a page opens. Move with the
trackball or Left and Right, and press Enter.

On the first page you read the app's name, its version and id, and what it asks for. While a line
about a permission is below the edge, the right button says "More" and scrolls down. When you have
seen all of them it says "Next". The words, in the order of the page, are:

| The page says | What the app can do |
|---|---|
| "Read your messages, old and new." | Read the messages in all your chats, also new ones as they arrive. The device keeps the last 1,000 |
| "Offer to send messages. You OK each one." | Ask you to send a message. Nothing goes out until you press Send |
| "See exactly where you are, or were last." | Read the position of the T-Deck's GPS as the receiver gives it, and how old it is. It cannot turn the GPS on |
| "Use the whole screen. It can look like a page of this device." | Draw anything on the whole screen, also the top bar. It can imitate a screen of the T-Deck |
| "See your contacts: names, when last heard, hops." | Read your contact list. It does not get your contacts' keys, only the first 6 bytes of each public key as an id |
| "See the names of your channels." | Read the names of your channels. It does not get their secrets |
| "Keep running after you leave it." | Go on when you leave it, also with the screen off, until you close it ([below](#leave-an-app-and-come-back)) |
| "Play sounds. Volume is in Settings." | Play short tones on the loudspeaker while it is open. You set how loud, or turn them off ([below](#set-how-loud-apps-are)) |

Reading messages, offering messages, seeing where you are and running on come first, always. Then comes what is new since you last allowed it, then the rest.

If the app asks for none of these, you read "It asks for nothing special." Every app can always
read keys pressed, trackball and touch, keep its own notes, and read the node's name, battery, time
and radio state. The page says so in one line: "Always: keys, touch, own notes, node name, battery."

You allow all the permissions the app asks for, or none. There is no switch for one of them.

If the app asks to both read messages and offer messages, the page adds a line in colour: "A message
it offers can contain what it read." This is the main risk. The app cannot send by itself, and you
see each message before it goes. But the app chooses the words of that message, and it can hide
something it read in them: part of a chat, a name, a time. Allow both permissions only to an app
whose author you trust.

The page adds a line in the same colour when the position can leave the device: "A message it offers
can contain where you are." (the app can also offer messages), and "A message it offers can contain what
it read or where you are." when it can read messages, offer them and see where you are. An app that can
see where you are and keep notes can also record where you have been. The device cannot tell it not to. For
one that may also keep running, the page says "It can record where you go while it runs."

The second page has three warnings:

1. "Only install apps you trust."
2. "A full-screen app can imitate device screens."
3. "Never type a passphrase or PIN into an app."

Below them: "Hold the trackball for 2 s or press Shift+$ to close.", "On newer keyboards also
Alt+Backspace." and a note that the choice lasts until you stop it in App details. Cancel leaves without opening the app. Allow opens it.
If the three warnings do not fit on the page, the right button says "More" first. It scrolls down, and
becomes "Allow" once you have seen all three. For an app that may keep running, the page begins with "It keeps
running with the screen off, until you close it." and says how to leave it and how to close it.

On this page the buttons look grey and do nothing for a moment: for 1.5 seconds after the page
appears, and until 0.7 seconds pass without any key. This stops a held key from allowing an app by
accident. Wait, then press again.

Bksp goes back one page, and cancels from the first page.

The approval is for the exact files. It covers `APP.CFG` and the `.LUA` files. It does not cover
pictures and other data files in the app's folder: the page says "Its pictures and data files are
not checked."

### Where an app gets your position

An app with the permission "See exactly where you are, or were last." can ask the T-Deck's GPS for
the position. It gets it only while the GPS is on: switched on in Settings, or by `gps on` or `gps once`
on the console (for the one search `gps once` makes). With the GPS off, it gets no position, although
the T-Deck still remembers the last one. When you switch the GPS off, an app stops getting it within a
moment. With the GPS on and no fix at the moment, it
gets the last position and how old it is. An app cannot switch the GPS on. If you do not want an app to
know where you are, do not allow it this, or turn the GPS off. The page does not warn about
what an app can keep: an app with this permission can also save the places it has seen, in its own
data on the card.

### Set how loud apps are

Open Settings, Sound, "App volume", and choose Off, Low, Medium or High. It is Low until you change it.
When you choose a new level you hear a short tone at that level; Off is silent. "No sample" with "Not
enough memory now." or "It could not be played now." means that you could not hear the tone; the level is
set all the same. The level is for all apps, and stays after a restart. A factory reset sets it back to
Low.

If the T-Deck cannot save a new level, the page says "Not saved: flash error." A lower level holds all the
same until the next restart, so Off always mutes; the old level comes back with the restart. A higher level
does not hold. Try again.

An app is not told how loud it is. A good app shows on the screen whatever it plays. The sound ends when
the app is closed, but not when the screen goes dark. If "App volume" is grey and says "Sound is not
available now.", restart the T-Deck.

### Leave an app and come back

An app with the permission "Keep running after you leave it." goes on when you leave it. Any other app closes instead. To leave:

- Hold the trackball. After about 1 second you read "Let go to leave". Let go. If you hold on, the app closes
  after 2 seconds.
- Or press Bksp when the app shows a page of the T-Deck's own style, or nothing yet. If the bottom line says
  that Bksp does something else there, it goes back or deletes a letter.
- Or tap "Leave" at the top of such a page.

You are back in the Apps list and read "Still running. Return from Apps." While the app runs, the top bar shows
`APP`, on every page. To come back, tap `APP`, or open the app's row, which is the first in Apps and says "Running.
Enter to return".

If you hold the trackball in an app that cannot go on, you read "Keep holding to close". Let go, and the app stays
open. In an app that you can leave, a click counts when you let the trackball go.

What an app can do while you do not see it:

- count time, follow new messages, read what you allowed it, and see where you are if you allowed that and the
  GPS is on;
- keep notes. The T-Deck saves them at most every 5 minutes, and when you leave, come back or close the app. If the
  power is cut, up to 5 minutes can be lost.

What it cannot do then: show anything, light the screen, play a sound, or ask to send a message. It gets none of
your keys, clicks or touches. It also runs much slower, with at most a tenth of the processor, so that messages and
the T-Deck's own pages go first.

An app that runs uses some battery, also with the screen off. How much depends on the app. Close the ones you do
not need.

The T-Deck closes the app in the background when WiFi is turned on, when a phone is pairing, when an update needs
your decision, and when it restarts or switches off. It does not open it again by itself. A line at the top says why,
and the app's row says it too, for example "Closed: WiFi was turned on.", until you open the app again.

### Close an app

There are three ways to close the app you are in. Each closes any app, whatever it does, and the app cannot stop it:

- Hold the trackball for 2 seconds.
- Press Shift+$.
- Press Alt+Backspace, on newer keyboards. This needs keyboard firmware of June 2025 or later. On an older
  keyboard it is a plain Backspace. Keep both keys down for a moment, and press no other key with them.

You return to the list. For an app that could have gone on, a line says that you closed it.

An app in the background closes when you hold the trackball for 2 seconds, on any page. You can also tap "Close" on
its row in Apps, press X there, or choose "Close it" in its details. Shift+$ and Alt+Backspace do nothing to it: they
are only for the app you are in.

An app may also close itself. The device closes an app when it needs the screen (for example for a
firmware update you must decide on), when a phone is pairing, and when WiFi is wanted. A page then
says why.

### WiFi and updates while an app runs

An app and the T-Deck's WiFi cannot run together, because they use the same memory.

- When the WiFi is on, no app opens. The row says "Turn WiFi off to open", and Enter shows "WiFi is on":
  "Apps and WiFi cannot run together. Turn WiFi off in Settings, then open the app."
- When the T-Deck turns WiFi on while an app runs, it closes the app first. You read "WiFi was
  turned on. Apps cannot run with it." Open the app again when the WiFi is off.
- An update that needs your decision, such as one found by the Firmware update app, closes the app
  so you can see it. See [ota.md](../ota.md#lilygo-t-deck) for the update ways.

### Confirm a message

An app with the permission to offer messages can ask to send one. It cannot send it. The T-Deck
opens a page of its own, and the app cannot draw on it or press its buttons. The app stands still
while the page is up.

The page title is the app's name in quotes and "wants to send". It shows:

- "To": the name of the contact or the channel.
- "Key": for a contact, its public key in hex, as many digits as fit. Compare it if you doubt the name.
- "Via": "Direct message", or for a channel for example "Public channel 0. Everyone on it can read
  this."
- the whole text of the message, below a line.

If two contacts or channels have the same name, the page adds "Another contact or channel has this
name." Look at the key.

Cancel is lit when the page opens. To send, move to Send with Left or Right and press Enter. Bksp
cancels. As on the approval page, the buttons ignore input for a moment after the page appears.
If nobody answers for 60 seconds, the page closes and nothing is sent.

After you press Send you may read "Sending...", then "Sent to" and the name, or "Waiting to be
sent.", or "Not sent. The radio is busy.", or "Not sent. Try again later." If the contact list
changed while the page was up, nothing is sent: "Not sent. The contact list changed." What goes out
is exactly the text shown.

An app cannot ask again at once. After you press Cancel or let a page time out, it must wait 5
seconds. After three such answers in a row, it cannot ask again until you open it again.

### Allow again after a change

If the files of an allowed app change on the card, the row says "Changed since you allowed it" and
the app asks again when you open it. The "Allow app?" page says "Changed since you allowed it." If
the version number is the same, it adds "Same version number, different files." A permission that is
new is marked "NEW:" and stands before the old ones; only reading and offering messages and seeing
where you are always come first. If nothing was added, the page says "Permissions are the same."

Read the page as for a new app. Allow it only if you expected the change. Cancel leaves it as it is:
the app does not open.

### Stop allowing an app

1. In Apps, press D on the app, or tap its "i". You can also open "Allowed apps" (shown when at
   least one app is allowed). It lists apps that are no longer on the card too.
2. Choose "Stop allowing".
3. The sheet "Stop allowing?" says the app will ask again before it opens and that its saved data
   stays. Choose "Stop allowing" (Cancel is lit when the sheet opens). You read "No longer allowed".

### Delete saved data

An app can keep data on the card, such as a high score or notes. It is encrypted, with a key from the
node and the app's id, so you cannot read it on a PC. The details page shows "Saved data" and its size.

1. Open the app's details (D, or the "i").
2. Choose "Delete saved data". It shows only when the app has saved data and is allowed.
3. The sheet "Delete saved data?" shows the size and says: this removes everything the app saved
   and cannot be undone. Choose "Delete". You read "Saved data deleted".

Delete the data before you stop allowing the app. When you stop allowing, the row for "Delete saved
data" goes away, and the data stays. If you later allow a new app with the same id, the approval has
an extra page, "Older saved data", with "Delete" and "Keep". "Delete" is lit when it opens. If you
keep it, that app can read it, whoever wrote it.

A list of allowed apps is kept in the T-Deck's flash memory, with room for 16 approvals. When it is
full you read "Allowed list is full" and "Remove an app in Allowed apps first."

### What an app can never do

Whatever you allow, an app cannot:

- send a message by itself. It can only ask, and you press Send;
- press Send for you, or change the text after you see it: while the page is up it gets no input
  and cannot draw;
- read your private key, your PIN, your WiFi settings, or a channel's secret;
- change the node's settings or the volume, or use the radio, Bluetooth or WiFi;
- read files on the card outside its own folder, or the saved data of another app (an app with the
  same id counts as the same app);
- keep running after you close it, or go on after you leave it unless you allowed that. One app runs at a time;
- start by itself, also after a restart;
- stop you from closing it. The 2 second hold always works; Shift+$ needs a working keyboard.

Limits on what this means:

- An app that may use the whole screen can draw a fake screen, for example one that asks for a PIN.
  The device cannot prevent it. Never type a passphrase or PIN into an app.
- An app with "Read your messages" can read all your chats. With "Offer to send messages" too, it
  can put what it read into a message it offers (see above).
- Apps from the card are not encrypted. Anyone with the card can change them. The approval
  catches a changed `APP.CFG` or `.LUA` file, but not a changed picture or data file.
- The app's output is not written to the device log.

### Messages you may see

| You read | What it means and what to do |
|---|---|
| "No card." and "Insert one to find apps." | No microSD card. Put one in |
| "Can't read the card" and "Enter: see why" | Press Enter to open the Storage screen |
| "No apps on the card." and "Copy app folders into APPS." | The `APPS` folder is missing or empty. Copy an app folder into it |
| "More apps not shown" and "32 apps is the most." | Take some apps off the card |
| "Broken: APP.CFG missing", "Broken: APP.CFG unreadable" or "Broken: MAIN.LUA missing" | Copy the whole app folder again, or ask the author for a fixed copy |
| "Broken: id does not match folder" | Rename the folder to the id in `APP.CFG` |
| "Too big: over 256 KB of code" or "Too big: wants over 1 MiB" | The T-Deck cannot open this app |
| "Needs a newer EmberMesh" | Update the firmware, then try again |
| "Turn WiFi off to open" or "WiFi is on" | Turn WiFi off in Settings |
| "App not opened" and "Finish or close this first." | Finish what you are typing, close the sheet, then open the app |
| "Could not save" and "App not opened." | Your choice could not be saved. Try again |
| "Last changes not saved" | The app ended before its data reached the card. Some of its latest changes are lost |
| "Data damaged" and "An older copy may be in use." | The app's data file was damaged. The app went on with an older copy |
| "No sample" and "Not enough memory now." or "It could not be played now." | The tone for a new volume could not be played. The level is set |
| "Not saved: flash error. It holds until the restart." | The new, lower volume holds, but the T-Deck could not save it. Press Enter to try again |
| "Not saved: flash error. Try again." | The T-Deck could not save the new volume, and the old one holds. Press Enter to try again |
| "It took too long to answer." | The app did not answer in 5 seconds and was stopped |
| "It ran out of memory." | The app used all its memory and was stopped |
| "The device needed the screen." | The T-Deck closed the app. Open it again |
| "Not on the card" in the row of an app that runs | The app goes on without the card. What it saves is kept until the card is back; if you close it before that, it is lost |
| "A phone is pairing." | The T-Deck closed the app so you can read the PIN. Open it again when done |
| `"Name" stopped` with "The app's message:" | The app has an error. The text under it is the app's own. Ask its author |

## Write your first app

This is a short example. It shows the whole screen, counts clicks of the trackball and keeps the
count. You need the repository and Rust to run it on a PC, as in
[building.md](../building.md). You do not need a T-Deck.

Make the folder `apps/HELLO` with two files. `apps/HELLO/APP.CFG`:

```text
api=1
id=HELLO
name=Hello
version=1.0
permissions=fullscreen
```

`apps/HELLO/MAIN.LUA`:

```lua
-- Hello: counts trackball clicks and keeps the count.
local clicks = tonumber(store.get("clicks") or "") or 0

local function draw()
  gfx.clear(0x0000)
  gfx.text(8, 8, "Hello from Lua", 0xFFFF)
  gfx.text(8, 32, "Clicks: " .. clicks, 0x07E0)
  gfx.text(8, 216, "Hold the trackball to close", 0x8410)
  gfx.present()
end

input.on(function(kind)
  if kind == "click" then
    clicks = clicks + 1
    store.set("clicks", tostring(clicks))
    draw()
  end
end)

draw()
```

`gfx` needs the permission `fullscreen`, so `APP.CFG` asks for it. The id is the folder's name. Colours
are RGB565 numbers. Nothing shows before `gfx.present()`.

Run it in the simulator, from the repository root:

```sh
cargo run -p em-ui --features sim --example run_app -- apps/HELLO /tmp/hello \
  "wait 1500" "shot start" click click "shot two"
```

The simulator opens the app as a T-Deck would, presses the trackball twice and writes pictures into
`/tmp/hello`: `start.png`, `two.png` (each also as `@3x.png`) and `end.png`. `two.png` should say
"Clicks: 2". The clicks are saved in the same folder, and the next run starts from there. The
simulator prints what the app wrote to its log and how it ended.

To try it on a T-Deck, copy `apps/HELLO` to `APPS/HELLO` on the card, as above. You will be asked to
allow it.

What next:

- All functions, limits and file rules: [Lua apps on the T-Deck](../develop/lua-apps.md).
- Ready-made pages, saved data, and messages: read `apps/NOTES/MAIN.LUA` and
  `apps/REPLY/MAIN.LUA`.
- Drawing and a timer: `apps/SNAKE/MAIN.LUA`.
