//! What the C layer asks of an app's surroundings, as safe Rust: `ffi` turns the C calls into
//! these.

use crate::ffi::{Block, Mailbox, Picture};
use crate::gfx::{self, Changed, Region};
use crate::heap::Heap;
use crate::host::{
    BUSY, Event, Host, Phase, PresentErr, REPLY_MAX, REQUEST_MAX, Reply, SEND_ASK, Stopped,
    UNSUPPORTED, Wait,
};
use crate::timers::Timers;
use crate::vm::{Permissions, Sources};

/// The longest text one `gfx.text` call draws, in bytes: more than the picture is wide in any
/// font, so that a huge string costs no time.
pub const TEXT_MAX: usize = 1024;

/// Bytes of output the host gets at once.
pub const LOG_PART: usize = 128;

/// The characters of an app's text, with a `?` for what could make it look like something else: bytes
/// that are not UTF-8, control characters except the ones in `keep`, line separators, and
/// characters that have no picture of their own, such as the ones that turn the direction of the
/// text around them.
fn printable<'a>(text: &'a [u8], keep: &'a str) -> impl Iterator<Item = char> + 'a {
    text.utf8_chunks()
        .flat_map(|part| {
            let bad = (!part.invalid().is_empty()).then_some('?');
            part.valid().chars().chain(bad)
        })
        .map(move |c| match c {
            _ if keep.contains(c) => c,
            _ if c.is_control() => '?',
            // The format characters (category Cf) and the two separators, U+2028 and U+2029.
            '\u{ad}'
            | '\u{600}'..='\u{605}'
            | '\u{61c}'
            | '\u{6dd}'
            | '\u{70f}'
            | '\u{890}'..='\u{891}'
            | '\u{8e2}'
            | '\u{180e}'
            | '\u{200b}'..='\u{200f}'
            | '\u{2028}'..='\u{202e}'
            | '\u{2060}'..='\u{206f}'
            | '\u{feff}'
            | '\u{fff9}'..='\u{fffb}'
            | '\u{110bd}'
            | '\u{110cd}'
            | '\u{13430}'..='\u{1343f}'
            | '\u{1bca0}'..='\u{1bca3}'
            | '\u{1d173}'..='\u{1d17a}'
            | '\u{e0000}'..='\u{e007f}' => '?',
            _ => c,
        })
}

/// What the app does next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Next {
    /// Nothing could call it any more.
    End,
    /// It must end.
    Stop,
    /// A timer's handler; `last`: it does not fire again.
    Timer { id: u32, last: bool },
    /// The handler for this event: of a page or a dialog, of new messages, of the answer to a
    /// request to send, or else of input. Never [`Event::Redraw`].
    Event(Event),
}

/// The item number that stands for a dialog.
const DIALOG: u8 = 255;

/// The app's page of widgets and the dialog over it, by their numbers. The firmware puts the number
/// into each event, so that one meant for something that is gone does not reach what is there now.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Pages {
    /// 0: none.
    page: u8,
    /// 0: none.
    dialog: u8,
    last: u8,
}

impl Pages {
    /// A number for the next one, 1 to 255; not one in use.
    pub fn next_number(&mut self) -> u8 {
        loop {
            self.last = self.last.wrapping_add(1);
            if ![0, self.page, self.dialog].contains(&self.last) {
                return self.last;
            }
        }
    }

    /// Whether either is there.
    fn any(self) -> bool {
        self.page != 0 || self.dialog != 0
    }

    /// Whether an event is for what is there now. One for the dialog ends it.
    fn take(&mut self, page: u8, item: u8) -> bool {
        let of = if item == DIALOG {
            &mut self.dialog
        } else {
            &mut self.page
        };
        if page == 0 || *of != page {
            return false;
        }
        if item == DIALOG {
            self.dialog = 0;
        }
        true
    }
}

/// Why a drawing call did nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GfxErr {
    /// The session has no picture.
    NoPicture,
    /// The sprite's data is shorter than its size.
    TooShort,
    /// The app has no `fullscreen` permission.
    Denied,
    /// The screen did not take the picture.
    Screen,
    /// The app must end.
    Stopped,
}

/// A running app's side of things.
pub struct Rt<'r> {
    pub heap: Heap<Block<'r>>,
    pub host: &'r mut dyn Host,
    pub sources: Sources<'r>,
    pub permissions: Permissions,
    pub picture: Option<Picture>,
    pub mailbox: Option<Mailbox>,
    pub changed: Changed,
    /// The app has asked to show its picture, whether that worked or not: the host may ask for it
    /// again.
    pub shown: bool,
    pub timers: Timers,
    /// The panel does not show the whole picture as it was at some moment: the next one must be
    /// sent in full. Only a full one that arrived ends this.
    pub needs_full: bool,
    /// An event came since a timer last had its turn.
    pub event_first: bool,
    /// It has an input handler.
    pub listens: bool,
    /// It has a page or a dialog.
    pub pages: Pages,
    /// It has a handler for new messages.
    pub news: bool,
    /// It has asked to send a message, and the answer has not come.
    pub asking: bool,
    pub random: u64,
    pub error: heapless::String<{ crate::vm::ERROR_MAX }>,
}

impl Rt<'_> {
    /// A random number (SplitMix64, the upper half). Not for secrets: it keeps scripts from
    /// predicting Lua's string hashes.
    pub fn seed(&mut self) -> u32 {
        self.random = self.random.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.random;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        ((z ^ (z >> 31)) >> 32) as u32
    }

    /// Keeps the text the app ended with, as far as it fits. It comes from the app, and is shown
    /// beside the system's own: it becomes one line of printable characters.
    pub fn fail(&mut self, text: &[u8]) {
        self.error.clear();
        for c in printable(text, "") {
            if self.error.push(c).is_err() {
                break;
            }
        }
    }

    /// Hands the start of an app's output to the host, made printable: how many bytes of it.
    /// At least one, when there are any.
    pub fn log(&mut self, text: &[u8]) -> usize {
        let mut part = &text[..text.len().min(LOG_PART)];
        // Not through the middle of a character, when the rest of it is there.
        if part.len() < text.len()
            && let Err(e) = str::from_utf8(part)
            && e.error_len().is_none()
            && e.valid_up_to() > 0
        {
            part = &part[..e.valid_up_to()];
        }
        let mut out = heapless::String::<LOG_PART>::new();
        for c in printable(part, "\n\t") {
            // A character is never longer than what it stands for, so all of it fits.
            let _ = out.push(c);
        }
        self.host.log(out.as_bytes());
        part.len()
    }

    /// Waits until there is something for the app to do.
    pub fn next(&mut self) -> Next {
        loop {
            let due = self.timers.next_due();
            let waits = self.listens || self.pages.any() || self.news || self.asking;
            if due.is_none() && !waits {
                return Next::End;
            }
            // The host gives an event before a due timer. Both get their turn: after an event, a
            // timer whose time has come is next, however many events are waiting. Not while the user is
            // asked whether to send a message: the host holds everything back then, timers too.
            if core::mem::take(&mut self.event_first)
                && !self.asking
                && let Some(t) = self.fire()
            {
                return t;
            }
            let wait = self.host.wait(due);
            self.event_first = matches!(wait, Wait::Event(_));
            match wait {
                Wait::Stop => return Next::Stop,
                Wait::Event(e) => {
                    let mine = match e {
                        Event::Redraw => {
                            if self.restore().is_err() {
                                return Next::Stop;
                            }
                            false
                        }
                        Event::Ui { page, item, .. } => {
                            let mine = self.pages.take(page, item);
                            // The dialog lay over the picture.
                            if mine && item == DIALOG && self.restore().is_err() {
                                return Next::Stop;
                            }
                            mine
                        }
                        Event::News => self.news,
                        Event::Answer { .. } => core::mem::take(&mut self.asking),
                        Event::Key(_) | Event::Ball { .. } | Event::Click | Event::Touch { .. } => {
                            self.listens
                        }
                    };
                    if mine {
                        return Next::Event(e);
                    }
                }
                Wait::Due => {
                    if let Some(t) = self.fire() {
                        return t;
                    }
                }
            }
        }
    }

    fn fire(&mut self) -> Option<Next> {
        let f = self.timers.fire(self.host.now_ms())?;
        Some(Next::Timer {
            id: f.id,
            last: f.last,
        })
    }

    /// The panel no longer shows the picture: sends all of it again, unless something else of the
    /// app has the screen.
    fn restore(&mut self) -> Result<(), Stopped> {
        self.needs_full = true;
        if self.shown && !self.pages.any() && self.present(true) == Err(GfxErr::Stopped) {
            return Err(Stopped);
        }
        Ok(())
    }

    /// The firmware shows a page of the app with this number, or a dialog over what was there.
    pub fn page_shown(&mut self, number: u8, dialog: bool) {
        if dialog {
            self.pages.dialog = number;
        } else {
            self.pages.page = number;
            self.pages.dialog = 0;
            // The picture comes back only when the app shows one again.
            self.shown = false;
        }
        self.needs_full = true;
    }

    fn canvas(&mut self) -> Result<&mut [u8], GfxErr> {
        if !self.permissions.fullscreen {
            return Err(GfxErr::Denied);
        }
        let picture = self.picture.as_mut().ok_or(GfxErr::NoPicture)?;
        Ok(picture.pixels_mut())
    }

    fn drew(&mut self, r: Option<Region>) {
        // Clipped once more: the host's text drawing says itself what it changed.
        let r = r.and_then(|r| Region::clip(r.x.into(), r.y.into(), r.w.into(), r.h.into()));
        if let Some(r) = r {
            self.changed.add(r);
        }
    }

    pub fn rect(&mut self, x: i32, y: i32, w: i32, h: i32, color: u16) -> Result<(), GfxErr> {
        let r = gfx::fill(self.canvas()?, x, y, w, h, color);
        self.drew(r);
        Ok(())
    }

    #[allow(clippy::too_many_arguments)] // the arguments of `gfx.blit`
    pub fn blit(
        &mut self,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        pixels: &[u8],
        key: Option<u16>,
    ) -> Result<(), GfxErr> {
        let r = gfx::blit(self.canvas()?, x, y, w, h, pixels, key)
            .map_err(|gfx::TooShort| GfxErr::TooShort)?;
        self.drew(r);
        Ok(())
    }

    pub fn text(&mut self, x: i32, y: i32, s: &[u8], color: u16) -> Result<(), GfxErr> {
        self.canvas()?;
        let s = &s[..s.len().min(TEXT_MAX)];
        // Up to the first byte that is not UTF-8 (or was cut in two above).
        let s = s.utf8_chunks().next().map_or("", |part| part.valid());
        let picture = self.picture.as_mut().ok_or(GfxErr::NoPicture)?;
        let r = self.host.text(picture.pixels_mut(), x, y, s, color);
        self.drew(r);
        Ok(())
    }

    /// Shows what changed, or everything; the pixels sent.
    pub fn present(&mut self, full: bool) -> Result<u32, GfxErr> {
        self.canvas()?;
        self.needs_full |= full;
        let full = self.needs_full;
        if !full && self.changed.rects().is_empty() {
            return Ok(0);
        }
        let picture = self.picture.as_ref().ok_or(GfxErr::NoPicture)?;
        // Also when it fails: then the host asks for the picture again.
        self.shown = true;
        let sent = self.host.present(picture.pixels(), full, &self.changed);
        match sent {
            Ok(n) => {
                self.changed.clear();
                self.needs_full = false;
                // The picture has the screen now.
                self.pages.page = 0;
                self.pages.dialog = 0;
                Ok(n)
            }
            // What changed, and that all of it is due, stays noted for the next try.
            Err(PresentErr::Screen) => Err(GfxErr::Screen),
            Err(PresentErr::Stopped) => Err(GfxErr::Stopped),
        }
    }

    /// Hands over the first `len` bytes of the mailbox's request and waits for the answer. Without a
    /// mailbox there are no operations.
    pub fn call(&mut self, op: u16, len: usize) -> Result<Reply, Stopped> {
        if self.mailbox.is_none() {
            return Ok(Reply {
                status: UNSUPPORTED,
                len: 0,
            });
        }
        // The answer to the last request may wait in the host already, which then takes another one:
        // `done` of this one would get that answer.
        if op == SEND_ASK && self.asking {
            return Ok(Reply {
                status: BUSY,
                len: 0,
            });
        }
        let reply = self.host.call(op, len.min(REQUEST_MAX))?;
        Ok(Reply {
            len: reply.len.min(REPLY_MAX),
            ..reply
        })
    }
}

/// The number C knows a touch phase by.
pub fn phase_code(p: Phase) -> i32 {
    match p {
        Phase::Down => 0,
        Phase::Move => 1,
        Phase::Up => 2,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_of_pages_skip_none_and_those_in_use() {
        let mut pages = Pages {
            page: 1,
            dialog: 255,
            last: 253,
        };
        let numbers: [u8; 4] = core::array::from_fn(|_| pages.next_number());
        assert_eq!(numbers, [254, 2, 3, 4]);
    }

    #[test]
    fn events_of_earlier_pages_are_dropped() {
        let mut pages = Pages {
            page: 7,
            dialog: 8,
            last: 8,
        };
        for (page, item, mine) in [
            (6, 1, false),
            (0, 1, false),
            (8, 1, false),
            (7, 1, true),
            (7, 254, true),
            (7, DIALOG, false),
            (8, DIALOG, true),
            (8, DIALOG, false),
            (0, DIALOG, false),
            (7, 1, true),
        ] {
            assert_eq!(pages.take(page, item), mine, "{page} {item}");
        }
        assert!(pages.any());
        pages.page = 0;
        assert!(!pages.any());
        assert!(!pages.take(0, 1), "0 is no page");
    }
}
