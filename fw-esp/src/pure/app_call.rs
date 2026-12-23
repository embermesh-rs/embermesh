//! The line on which an app's thread asks the UI task for something, one call at a time.
//!
//! The bytes of a call are in a mailbox, which this module does not know: it says whose turn it is.
//!
//! - [`Line::ask`] publishes a call with a release store. From there the mailbox belongs to whoever
//!   answers, and [`Line::take`], which sees the call with an acquire load, sees the request.
//! - [`Line::answer`] is a release store too. The app's thread touches the mailbox again only when
//!   [`Line::answer_to`] has seen the answer to this very call with an acquire load.
//! - No number comes twice, so an answer to a call of an app that is gone is nobody's. A call that
//!   such an app has left is forgotten with [`Line::forget`].

use core::sync::atomic::{AtomicU32, Ordering};

use em_lua::host::{REPLY_MAX, REQUEST_MAX, Reply};

/// A call that waits for its answer. There is one of it, and the answer takes it away: whoever has
/// it has the mailbox.
#[derive(Debug, PartialEq, Eq)]
pub struct Call {
    id: u32,
    /// The operation.
    pub op: u16,
    /// Bytes of request, at most [`REQUEST_MAX`].
    pub len: usize,
}

/// The line (see the module documentation).
#[derive(Debug, Default)]
pub struct Line {
    /// The operation of the last call, and the length of its request.
    call: AtomicU32,
    /// The number of the last call. Only the app's thread changes it.
    asked: AtomicU32,
    /// The last one that was taken or forgotten. Only the UI task uses it.
    taken: AtomicU32,
    /// The status of the last answer, and its length.
    reply: AtomicU32,
    /// The number of the call it is for.
    answered: AtomicU32,
}

/// Two numbers of 16 bits in one.
const fn pack(high: u16, low: u16) -> u32 {
    (high as u32) << 16 | low as u32
}

/// `len`, or `max` if that is less. Both maxima fit.
fn clamped(len: usize, max: usize) -> u16 {
    u16::try_from(len.min(max)).unwrap_or(u16::MAX)
}

impl Line {
    /// Nobody has asked for anything.
    pub const fn new() -> Self {
        Self {
            call: AtomicU32::new(0),
            asked: AtomicU32::new(0),
            taken: AtomicU32::new(0),
            reply: AtomicU32::new(0),
            answered: AtomicU32::new(0),
        }
    }

    // ---- the app's thread ------------------------------------------------------------------------

    /// Asks for `op`, with `len` bytes of request in the mailbox, which this gives away. The call's
    /// number.
    pub fn ask(&self, op: u16, len: usize) -> u32 {
        let id = self.asked.load(Ordering::Relaxed).wrapping_add(1);
        let call = pack(op, clamped(len, REQUEST_MAX));
        self.call.store(call, Ordering::Relaxed);
        self.asked.store(id, Ordering::Release);
        id
    }

    /// The answer to the call `id`, once it is there. Then the mailbox is the app's again.
    pub fn answer_to(&self, id: u32) -> Option<Reply> {
        if self.answered.load(Ordering::Acquire) != id {
            return None;
        }
        let r = self.reply.load(Ordering::Relaxed);
        Some(Reply {
            // `answer` put a byte there.
            status: (r >> 16) as u8,
            len: usize::from(r as u16),
        })
    }

    // ---- the UI task -------------------------------------------------------------------------------

    /// The call that nobody has taken yet.
    pub fn take(&self) -> Option<Call> {
        let id = self.asked.load(Ordering::Acquire);
        if id == self.taken.load(Ordering::Relaxed) {
            return None;
        }
        self.taken.store(id, Ordering::Relaxed);
        let call = self.call.load(Ordering::Relaxed);
        Some(Call {
            id,
            op: (call >> 16) as u16,
            len: usize::from(call as u16),
        })
    }

    /// Answers a call, and gives the mailbox back.
    pub fn answer(&self, call: Call, reply: Reply) {
        let r = pack(reply.status.into(), clamped(reply.len, REPLY_MAX));
        self.reply.store(r, Ordering::Relaxed);
        self.answered.store(call.id, Ordering::Release);
    }

    /// The app is gone, and there is no thread of one: nobody waits for its last call.
    pub fn forget(&self) {
        let id = self.asked.load(Ordering::Acquire);
        self.taken.store(id, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    const OK: Reply = Reply { status: 0, len: 3 };

    #[test]
    fn a_call_is_taken_once_and_its_answer_is_its_own() {
        let l = Line::new();
        assert_eq!(l.take(), None);
        let first = l.ask(0x0801, 77);
        assert_eq!(l.answer_to(first), None);
        let call = l.take().unwrap();
        assert_eq!((call.op, call.len), (0x0801, 77));
        assert_eq!(l.take(), None);
        l.answer(call, OK);
        assert_eq!(l.answer_to(first), Some(OK));
        let second = l.ask(0xffff, 0);
        assert_ne!(second, first);
        assert_eq!(l.answer_to(second), None, "the last answer is not for it");
        assert_eq!(l.take().unwrap().op, 0xffff);
    }

    #[test]
    fn a_dead_call_is_never_taken_or_answered() {
        let l = Line::new();
        // One that was taken and never answered, and one that nobody took.
        l.ask(1, 1);
        let dead = l.take().unwrap();
        l.forget();
        l.ask(2, 1);
        l.forget();
        assert_eq!(l.take(), None);
        let id = l.ask(3, 1);
        l.answer(dead, OK);
        assert_eq!(l.answer_to(id), None);
        assert_eq!(l.take().unwrap().op, 3);
    }

    #[test]
    fn lengths_are_cut_on_both_sides() {
        let l = Line::new();
        let id = l.ask(1, usize::MAX);
        let call = l.take().unwrap();
        assert_eq!(call.len, REQUEST_MAX);
        let long = Reply {
            status: 255,
            len: usize::MAX,
        };
        l.answer(call, long);
        let len = REPLY_MAX;
        assert_eq!(l.answer_to(id), Some(Reply { status: 255, len }));
    }

    /// What one side wrote before it gave the mailbox away, the other one sees.
    #[test]
    fn the_mailbox_changes_hands() {
        let l = Line::new();
        // Each side writes with no order of its own.
        let mailbox = AtomicU32::new(0);
        thread::scope(|s| {
            s.spawn(|| {
                for i in 1..=2_000u32 {
                    mailbox.store(i, Ordering::Relaxed);
                    let id = l.ask(i as u16, 4);
                    let r = loop {
                        if let Some(r) = l.answer_to(id) {
                            break r;
                        }
                        thread::yield_now();
                    };
                    assert_eq!(r.len, (i % 100) as usize);
                    assert_eq!(mailbox.load(Ordering::Relaxed), i * 2);
                }
            });
            for i in 1..=2_000u32 {
                let call = loop {
                    if let Some(c) = l.take() {
                        break c;
                    }
                    thread::yield_now();
                };
                assert_eq!(u32::from(call.op), i);
                assert_eq!(mailbox.load(Ordering::Relaxed), i);
                mailbox.store(i * 2, Ordering::Relaxed);
                let len = (i % 100) as usize;
                l.answer(call, Reply { status: 0, len });
            }
        });
    }
}
