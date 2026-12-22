//! Runs an untrusted Lua app: it can use up its own memory block and its time, and nothing else.
//!
//! - [`host`]: what an app can ask of the device, as a trait. It knows nothing of Lua, so another
//!   interpreter can use it.
//! - [`vm`]: loads an app's sources into one memory block and runs it to its end.
//! - [`gfx`], [`timers`]: the picture and the timers, also without Lua.
//! - `std_run` (not on the chip): runs an app on a thread of its own, with a time limit.
//!
//! # What an app gets
//!
//! The Lua libraries `string`, `table`, `math`, `utf8`, `coroutine` and the basic functions, without
//! `load`, `loadfile`, `dofile`, `string.dump`, finalizers (`__gc`) and to-be-closed variables.
//! There is no `io`, `os`, `debug` or `package`. Only source text is run, never precompiled code.
//!
//! | function | does |
//! |---|---|
//! | `require(name)` | the value of the app's own source `name.lua` (`a.b` is `a/b.lua`), run once |
//! | `log(v)`, `print(...)` | writes to the log; never waits, text may be lost; control and format characters except newline and tab become `?` |
//! | `input.on(fn)`, `input.on(nil)` | calls `fn("key", char)`, `fn("ball", dx, dy)`, `fn("click")` and `fn("touch", x, y, "down"/"move"/"up")` |
//! | `timer.after(ms, fn)`, `timer.every(ms, fn)` | a timer's id; at most [`timers::MAX`] at a time |
//! | `timer.cancel(id)` | whether the timer was there |
//! | `timer.now()` | milliseconds since some moment |
//! | `gfx.clear(color)`, `gfx.rect(x, y, w, h, color)`, `gfx.blit(x, y, w, h, pixels [, key])`, `gfx.text(x, y, s, color)` | draw into the picture |
//! | `gfx.present([full])` | shows the changed parts (or everything); the number of pixels sent |
//! | `ui.close()` | ends the app |
//! | `ui.label(t)`, `ui.field(t)`, `ui.button(t)`, `ui.list(t)` | make `t` an item of a page |
//! | `ui`, `store`, `assets`, `node`, `contacts`, `channels`, `messages`, `send`: all else | ask the firmware, see [`host::Host::call`] |
//! | `API` | 1; more with every function that is added |
//!
//! `gfx` needs [`vm::Permissions::fullscreen`]. What the firmware is asked it allows or refuses
//! itself. `main.lua` runs first, then the handlers, one at a time. The app ends when `main.lua` has
//! returned and no handler, no timer, no page and no request to send is left. The error it
//! ends with is one line without control and format characters.
//!
//! # Stopping
//!
//! [`vm::StopFlag`] is set by another thread. The interpreter reads it before every instruction,
//! before every library function and in every loop whose length a script can choose beyond one
//! pass over its own memory. It then leaves the interpreter for good. That is no Lua error: no
//! `pcall`, message handler or coroutine sees it, and no further instruction of the app runs.

#![cfg_attr(target_os = "none", no_std)]
#![deny(unsafe_code)]

// All `unsafe` that runs on the chip; every block says why it holds. (`std_run` has
// a little more.)
#[allow(unsafe_code)]
mod ffi;
pub mod gfx;
pub mod heap;
pub mod host;
mod num;
mod rt;
#[cfg(not(target_os = "none"))]
pub mod std_run;
pub mod timers;
pub mod vm;
