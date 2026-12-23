//! What an app can ask of the device it runs on. Nothing in here depends on the interpreter.

use crate::gfx::{Changed, Region};

/// Something the user did, or the screen asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    /// A key, as the keyboard's byte.
    Key(u8),
    /// The trackball turned.
    Ball {
        /// Steps to the right.
        dx: i8,
        /// Steps down.
        dy: i8,
    },
    /// The trackball was pressed.
    Click,
    /// A finger on the screen.
    Touch {
        /// Column.
        x: u16,
        /// Row.
        y: u16,
        /// What it did.
        phase: Phase,
    },
    /// The panel lost the picture (it slept): the runtime sends all of it again. The app does not
    /// see this one. It must never be dropped, also when a queue of events is full: nothing else
    /// tells the runtime, and the app would go on sending only what changes.
    Redraw,
    /// The user did something on the app's page of widgets or in its dialog.
    ///
    /// A dialog is over with the choice of a button, and that must always arrive, also when the app
    /// gave no function for it: until then the app counts as waiting for it.
    Ui {
        /// The number of the page or dialog it belongs to, from the request that showed it: one meant
        /// for an earlier one is dropped.
        page: u8,
        /// The item, from 1; 254 is the page's `back`, 255 the dialog.
        item: u8,
        /// The row of a list or the button of a dialog, from 1; else 0.
        arg: u16,
    },
    /// There are new messages. Like [`Event::Redraw`] it is kept outside a queue that can be full;
    /// several become one.
    News,
    /// The user has answered the app's request to send a message. Never dropped either: there is at
    /// most one request at a time.
    Answer {
        /// 0 sent, 1 failed, 2 cancelled, 3 nobody answered in time.
        code: u8,
    },
}

/// The most bytes in the request of a [`Host::call`].
pub const REQUEST_MAX: usize = 8192;
/// The most bytes in the reply to one.
pub const REPLY_MAX: usize = 16_448;
/// The [`Reply::status`] of a call that this device does not have.
pub const UNSUPPORTED: u8 = 9;
/// The status of a reply to a second request to send, while the first is open.
pub(crate) const BUSY: u8 = 6;
/// The operation `send.ask`.
pub(crate) const SEND_ASK: u16 = 0x0801;

/// The answer to a [`Host::call`]. Its bytes are in the session's
/// [`Mailbox`](crate::vm::Mailbox).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reply {
    /// 0 when it worked, else why not.
    pub status: u8,
    /// Bytes of reply. More than [`REPLY_MAX`] count as that many.
    pub len: usize,
}

/// The app must end; there is no answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stopped;

/// What a finger did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    /// It touched the screen.
    Down,
    /// It moved.
    Move,
    /// It left the screen.
    Up,
}

/// Why [`Host::wait`] returned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Wait {
    /// Something happened.
    Event(Event),
    /// The time asked for has come.
    Due,
    /// The app must end.
    Stop,
}

/// Why a picture was not shown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PresentErr {
    /// The app must end. Nothing of it runs any more, so it never draws again.
    Stopped,
    /// The screen refused it. The app sees an error and may draw again.
    Screen,
}

/// The device, as one app sees it. The runtime calls it on the app's thread, one call at a time.
/// No method may unwind.
///
/// Everything an app passes in is untrusted: any text, any coordinates.
///
/// There is no method to send a message, so no app can. An operation of [`Host::call`] about one may
/// only *ask*: the user confirms every message outside the app.
pub trait Host {
    /// Milliseconds since some moment; never goes back.
    fn now_ms(&self) -> u64;

    /// Code of the app starts to run: `main.lua`, or a handler. It ends with the next call of this
    /// or of [`Host::wait`], or with the app. A limit on the time a callback takes counts from
    /// here: two can follow each other without a wait between them.
    fn callback_start(&mut self) {}

    /// Takes a piece of the app's output, at most a few hundred bytes: UTF-8 without control or
    /// format characters, except `\n` at the end of a line and `\t`. An app can begin a line of its
    /// own with any text, so where other lines are near, mark every line as the app's.
    ///
    /// It must return at once, also when the text has nowhere to go: a log that waits for its reader
    /// would let an app that prints without end outlive its stop. [`LogRing`] drops and counts what
    /// does not fit.
    fn log(&mut self, text: &[u8]);

    /// Waits for an event, but not past `until_ms` (`None`: for as long as it takes). Returns at
    /// once when the app must end. An event that is there already comes before [`Wait::Due`].
    fn wait(&mut self, until_ms: Option<u64>) -> Wait;

    /// Draws a line of text with its top left corner at `x`, `y` into `pic`
    /// ([`gfx::BYTES`](crate::gfx::BYTES) long) and returns the region it changed. The place can be
    /// far outside: up to 2^30 either way.
    fn text(&mut self, pic: &mut [u8], x: i32, y: i32, s: &str, color: u16) -> Option<Region>;

    /// Shows the picture: all of it when `full`, else the `changed` regions. Returns the pixels
    /// sent.
    ///
    /// It returns only once nobody reads `pic` any more, whatever the result. The app draws into the
    /// same memory right after an `Ok` or a [`PresentErr::Screen`], so a time limit must first take
    /// the picture back from its reader. After [`PresentErr::Stopped`] nothing draws again, but the
    /// memory may be freed.
    ///
    /// # Errors
    ///
    /// See [`PresentErr`].
    fn present(&mut self, pic: &[u8], full: bool, changed: &Changed) -> Result<u32, PresentErr>;

    /// Asks the firmware for operation `op`. The request is the first `len` bytes of the session's
    /// [`Mailbox`](crate::vm::Mailbox), at most [`REQUEST_MAX`]; the reply will be there too. Waits
    /// until it is answered or the app must end.
    ///
    /// Without an answer the mailbox still belongs to whoever answers. So a host on two threads:
    ///
    /// - publishes the call with a release store, and nothing on the app's thread touches the mailbox
    ///   from there until an acquire load has seen the answer to this very call (its id, and no id
    ///   comes twice);
    /// - forgets a call that is still open when the session ends;
    /// - clamps both lengths on its own side too.
    ///
    /// Whether the app may do this is decided there, never here. The default has no operations.
    ///
    /// # What is in it
    ///
    /// The numbers of the operations are in `em-appkit`'s `call`, the encoding in its `value`. The
    /// request is one array, and has always all the elements the function can have: one the app left
    /// out is nil. Most are the function's arguments in order. The others:
    ///
    /// | operation | request |
    /// |---|---|
    /// | `ui.page` | the page's number, whether it has a `back`, the array of items |
    /// | `ui.dialog` | the dialog's number, `text`, `buttons` |
    /// | `messages.on` | whether there is a function |
    /// | `send.ask` | `chat`, `text` |
    ///
    /// An item is a map: its `kind` (`label`, `field`, `button` or `list`), whichever of `id`,
    /// `text`, `style`, `max` and `items` the app gave, and `on_enter`, `on_click` or `on_pick` =
    /// true when there is a function for it. There are at most 253 items. Beyond that and the
    /// encoding, nothing about these values was checked.
    ///
    /// The reply is the function's result. That of `contacts.list` is an array of its two results,
    /// that of `messages.since` one of its three.
    ///
    /// A new page takes the place of the last one, its dialog and the picture; a dialog lies over
    /// what is there; a picture that [`Host::present`] took ends both. When a dialog over a picture
    /// ends, the runtime sends the whole picture again by itself.
    ///
    /// # Errors
    ///
    /// [`Stopped`]. Nothing of the app runs any more, and nobody reads the mailbox.
    fn call(&mut self, op: u16, len: usize) -> Result<Reply, Stopped> {
        let _ = (op, len);
        Ok(Reply {
            status: UNSUPPORTED,
            len: 0,
        })
    }
}

/// The last `N` bytes of output nobody has read yet. Writing never waits: when there is no room, the
/// oldest bytes are dropped and counted, because what an app said last tells why it failed.
#[derive(Clone, Debug)]
pub struct LogRing<const N: usize> {
    buf: [u8; N],
    start: usize,
    len: usize,
    lost: u32,
}

impl<const N: usize> Default for LogRing<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize> LogRing<N> {
    /// An empty one.
    pub const fn new() -> Self {
        Self {
            buf: [0; N],
            start: 0,
            len: 0,
            lost: 0,
        }
    }

    /// Bytes waiting.
    pub fn len(&self) -> usize {
        self.len
    }

    /// Whether nothing is waiting.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Adds `text`, over the oldest bytes when there is no room. Takes time for at most `N` bytes.
    pub fn push(&mut self, text: &[u8]) {
        let fits = &text[text.len().saturating_sub(N)..];
        let over = (self.len + fits.len()).saturating_sub(N);
        if over > 0 {
            self.start = (self.start + over) % N;
            self.len -= over;
        }
        for &b in fits {
            self.buf[(self.start + self.len) % N] = b;
            self.len += 1;
        }
        let lost = u32::try_from(text.len() - fits.len() + over).unwrap_or(u32::MAX);
        self.lost = self.lost.saturating_add(lost);
    }

    /// Takes the oldest bytes out into `out`; how many.
    pub fn pop(&mut self, out: &mut [u8]) -> usize {
        let n = out.len().min(self.len);
        for b in &mut out[..n] {
            *b = self.buf[self.start];
            self.start = (self.start + 1) % N;
        }
        self.len -= n;
        n
    }

    /// Bytes dropped since the last call.
    pub fn take_lost(&mut self) -> u32 {
        core::mem::take(&mut self.lost)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events_stay_small() {
        // They are copied through a queue in internal memory.
        assert!(size_of::<Event>() <= 8);
    }

    #[test]
    fn a_full_log_drops_and_counts() {
        let mut r = LogRing::<4>::new();
        r.push(b"ab");
        r.push(b"cde");
        assert_eq!((r.len(), r.take_lost(), r.take_lost()), (4, 1, 0));
        let mut out = [0; 3];
        assert_eq!((r.pop(&mut out), out), (3, *b"bcd"), "the newest stay");
        r.push(b"xyz!");
        let mut out = [0; 9];
        assert_eq!(r.pop(&mut out), 4);
        assert_eq!(&out[..4], b"xyz!", "around the end");
        assert_eq!((r.take_lost(), r.is_empty()), (1, true));
        r.push(b"a long text");
        assert_eq!((r.pop(&mut out), r.take_lost()), (4, 7));
        assert_eq!(&out[..4], b"text");
        assert_eq!(r.pop(&mut out), 0);
    }

    #[test]
    fn a_log_without_room_takes_nothing() {
        let mut r = LogRing::<0>::new();
        r.push(b"abc");
        assert_eq!((r.pop(&mut [0; 2]), r.take_lost()), (0, 3));
    }
}
