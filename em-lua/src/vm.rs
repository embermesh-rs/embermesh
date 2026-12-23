//! Loading and running an app.

use core::sync::atomic::{AtomicI32, Ordering};

use crate::ffi::{self, Block, Outcome};
use crate::gfx::Changed;
use crate::heap::{CELL, Heap};
use crate::host::Host;
use crate::rt::{Pages, Rt};
use crate::timers::Timers;

pub use crate::ffi::{Mailbox, Picture};

/// The block of an app that asks for nothing else.
pub const DEFAULT_BLOCK: usize = 256 * 1024;
/// The largest block an app gets; what is beyond stays unused.
pub const MAX_BLOCK: usize = 1024 * 1024;
/// The least heap an app is started with, next to its sources.
pub const MIN_HEAP: usize = 48 * 1024;
/// The longest name of a source, with `.lua`.
pub const NAME_MAX: usize = 60;
/// The longest error text kept.
pub const ERROR_MAX: usize = 512;

/// One source file of an app.
#[derive(Clone, Copy, Debug)]
pub struct Source<'a> {
    /// Its name: `main.lua`, `util.lua`, `lib/draw.lua`.
    pub name: &'a str,
    /// Lua source text.
    pub text: &'a [u8],
}

/// Why an app was not loaded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoadErr {
    /// There is no `main.lua`.
    NoMain,
    /// The sources leave less than [`MIN_HEAP`] of the block.
    TooBig,
    /// A source's name is not one `require` can find, or is there twice.
    BadName,
}

/// How an app ended.
// The text is as large as the interface asks for; there is one `End` per app, never a list.
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum End {
    /// By itself.
    Finished,
    /// By the [`StopFlag`], the host, or for want of fuel.
    Stopped,
    /// Its block was too small.
    NoMemory,
    /// With an error; the text is the app's: one printable line, but not to be trusted.
    Error(heapless::String<ERROR_MAX>),
}

/// What the user allowed an app. Nothing, unless said otherwise.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Permissions {
    /// It may take the whole screen: without it every `gfx` function is an error.
    pub fullscreen: bool,
}

/// Tells an app to end. Another thread sets it, at any moment.
#[derive(Debug, Default)]
pub struct StopFlag(AtomicI32);

impl StopFlag {
    /// Not set.
    pub const fn new() -> Self {
        Self(AtomicI32::new(0))
    }

    /// The app must end. There is no way back: a new app gets a new flag.
    pub fn set(&self) {
        self.0.store(1, Ordering::Release);
    }

    /// Whether it must.
    pub fn is_set(&self) -> bool {
        self.0.load(Ordering::Acquire) != 0
    }

    /// Where C reads it.
    pub(crate) fn as_ptr(&self) -> *const i32 {
        self.0.as_ptr()
    }
}

/// Addresses in the stack [`App::run`] is called on, which grows down.
#[derive(Clone, Copy, Debug)]
pub struct StackLimits {
    /// Below this, a call is the Lua error "C stack overflow".
    pub soft: usize,
    /// Below this, the error comes without running a message handler. Under it there must be room
    /// for the largest C or Rust function without a check of its own, and for interrupts.
    pub hard: usize,
}

/// The sources in the tail of an app's block: `name length (1), text length (4), name, text`, one
/// after the other.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Sources<'b>(&'b [u8]);

const RECORD: usize = 5;

impl<'b> Sources<'b> {
    fn bytes(src: &[Source]) -> Option<usize> {
        src.iter().try_fold(0usize, |sum, s| {
            u32::try_from(s.text.len()).ok()?;
            sum.checked_add(RECORD + s.name.len())?
                .checked_add(s.text.len())
        })
    }

    /// The text of `name`.
    pub fn find(&self, name: &[u8]) -> Option<&'b [u8]> {
        let mut rest = self.0;
        loop {
            let (head, after) = rest.split_first_chunk::<RECORD>()?;
            let [n, len @ ..] = *head;
            let (this, after) = after.split_at_checked(usize::from(n))?;
            let (text, after) = after.split_at_checked(u32::from_le_bytes(len) as usize)?;
            if n != 0 && this == name {
                return Some(text);
            }
            rest = after;
        }
    }
}

/// Whether `require` can find it: parts of letters, digits, `_` and `-`, joined by `/`, with
/// `.lua` at the end.
fn good_name(name: &str) -> bool {
    name.len() <= NAME_MAX
        && name.strip_suffix(".lua").is_some_and(|stem| {
            stem.split('/').all(|part| {
                !part.is_empty()
                    && part
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
            })
        })
}

/// An app that is loaded and not started.
#[derive(Debug)]
pub struct App<'b> {
    heap: &'b mut [u64],
    sources: Sources<'b>,
    seed: u32,
    permissions: Permissions,
}

/// An app whose sources are being copied into its block, a piece at a time: all of them at once can
/// take longer than a device may stand still.
pub struct Loading<'b, 's> {
    heap: &'b mut [u64],
    /// Room for all sources, see [`Sources`].
    tail: &'b mut [u8],
    src: &'s [Source<'s>],
    seed: u32,
    /// So many bytes of `tail` are written.
    done: usize,
    /// The source that is next, or being copied.
    file: usize,
    /// So many bytes of its text are copied.
    at: usize,
}

impl core::fmt::Debug for Loading<'_, '_> {
    /// Without the sources.
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Loading")
            .field("done", &self.done)
            .field("bytes", &self.tail.len())
            .finish_non_exhaustive()
    }
}

impl<'b> Loading<'b, '_> {
    fn put(&mut self, bytes: &[u8]) {
        // `App::begin` has made the tail large enough for all of them.
        let end = self.done + bytes.len();
        self.tail[self.done..end].copy_from_slice(bytes);
        self.done = end;
    }

    /// Copies about `max` bytes more, and one at least. Whether there is more to do.
    pub fn step(&mut self, max: usize) -> bool {
        let mut left = max.max(1);
        while let Some(&Source { name, text }) = self.src.get(self.file) {
            if left == 0 {
                return true;
            }
            if self.at == 0 {
                // Both fit: `App::begin` has checked them.
                self.put(&[name.len() as u8]);
                self.put(&(text.len() as u32).to_le_bytes());
                self.put(name.as_bytes());
            }
            let n = left.min(text.len() - self.at);
            self.put(&text[self.at..self.at + n]);
            self.at += n;
            left -= n;
            if self.at == text.len() {
                self.file += 1;
                self.at = 0;
            }
        }
        // What is left (the rounding up to whole cells) reads as records without a name.
        self.tail[self.done..].fill(0);
        false
    }

    /// The app, with whatever was not copied yet copied now. It has no [`Permissions`] yet.
    pub fn finish(mut self) -> App<'b> {
        while self.step(usize::MAX) {}
        App {
            heap: self.heap,
            sources: Sources(self.tail),
            seed: self.seed,
            permissions: Permissions::default(),
        }
    }
}

impl<'b> App<'b> {
    /// Copies the sources to the end of `block`; the rest of it becomes the app's heap. `seed` is
    /// any random number. The app has no [`Permissions`] yet.
    ///
    /// # Errors
    ///
    /// See [`LoadErr`].
    pub fn load(block: &'b mut [u64], src: &[Source], seed: u32) -> Result<Self, LoadErr> {
        Self::begin(block, src, seed).map(Loading::finish)
    }

    /// Like [`App::load`], but only checks: the copying is left to [`Loading`].
    ///
    /// # Errors
    ///
    /// See [`LoadErr`].
    pub fn begin<'s>(
        block: &'b mut [u64],
        src: &'s [Source<'s>],
        seed: u32,
    ) -> Result<Loading<'b, 's>, LoadErr> {
        for (i, s) in src.iter().enumerate() {
            if !good_name(s.name) || src[..i].iter().any(|o| o.name == s.name) {
                return Err(LoadErr::BadName);
            }
        }
        if !src.iter().any(|s| s.name == "main.lua") {
            return Err(LoadErr::NoMain);
        }
        let cells = block.len().min(MAX_BLOCK / CELL);
        let heap = Sources::bytes(src)
            .and_then(|n| cells.checked_sub(n.div_ceil(CELL)))
            .filter(|&heap| heap >= MIN_HEAP / CELL)
            .ok_or(LoadErr::TooBig)?;
        let (heap, tail) = block[..cells].split_at_mut(heap);
        Ok(Loading {
            heap,
            tail: ffi::bytes_mut(tail),
            src,
            seed,
            done: 0,
            file: 0,
            at: 0,
        })
    }

    /// Gives the app what the user allowed.
    #[must_use]
    pub fn allow(mut self, permissions: Permissions) -> Self {
        self.permissions = permissions;
        self
    }

    /// Runs the app on this thread until it ends. Afterwards nothing uses the block or the
    /// picture. A thread that is in here may also be deleted at any instruction: the app's state
    /// is in the block and on this stack only.
    ///
    /// `picture` is drawn into only with [`Permissions::fullscreen`]. Without a `mailbox` the app
    /// cannot ask the firmware anything ([`Host::call`]). With `fuel`, the app is
    /// stopped after about that many thousand instructions of the interpreter.
    pub fn run(
        self,
        host: &mut dyn Host,
        picture: Option<Picture>,
        mailbox: Option<Mailbox>,
        stack: StackLimits,
        stop: &StopFlag,
        fuel: Option<u32>,
    ) -> End {
        let mut rt = Rt {
            heap: Heap::new(Block::new(self.heap)),
            host,
            sources: self.sources,
            permissions: self.permissions,
            picture,
            mailbox,
            changed: Changed::new(),
            shown: false,
            // The first one takes the screen over, so nothing of what was there may stay.
            needs_full: true,
            event_first: false,
            timers: Timers::new(),
            listens: false,
            pages: Pages::default(),
            news: false,
            asking: false,
            random: u64::from(self.seed),
            error: heapless::String::new(),
        };
        let outcome = ffi::run(&mut rt, stack, stop, fuel);
        // Also after a stop: the interpreter is never left in the middle of an allocation.
        debug_assert!(outcome == Outcome::Damaged || rt.heap.check());
        match outcome {
            Outcome::Finished => return End::Finished,
            Outcome::Stopped => return End::Stopped,
            Outcome::NoMemory => return End::NoMemory,
            Outcome::Error => {}
            Outcome::Damaged => rt.fail(b"the app's memory was damaged"),
            Outcome::Panic => rt.fail(b"error outside a protected call"),
        }
        End::Error(rt.error)
    }
}

#[cfg(test)]
mod tests {
    use std::vec;
    use std::vec::Vec;

    use super::*;
    use crate::gfx::Region;
    use crate::host::{PresentErr, REPLY_MAX, REQUEST_MAX, Reply, Stopped, UNSUPPORTED, Wait};

    const MAIN: Source = Source {
        name: "main.lua",
        text: b"return 1",
    };

    fn load(cells: usize, src: &[Source]) -> Result<(), LoadErr> {
        App::load(&mut vec![0; cells], src, 1).map(drop)
    }

    #[test]
    fn an_app_can_move_to_its_thread() {
        fn send<T: Send>() {}
        send::<App>();
        send::<Picture>();
        send::<Mailbox>();
    }

    #[test]
    fn names_are_checked() {
        let named = |name| [MAIN, Source { name, text: b"" }];
        for good in ["a.lua", "lib/Draw-2_x.lua", "a/b/c.lua"] {
            assert_eq!(load(10_000, &named(good)), Ok(()), "{good}");
        }
        let long = "x".repeat(NAME_MAX - 3) + ".lua";
        for bad in [
            "", ".lua", "a", "a.txt", "/a.lua", "a//b.lua", "../a.lua", "a b.lua", "a.b.lua",
            "é.lua", "a\0.lua", "main.lua", &long,
        ] {
            assert_eq!(load(10_000, &named(bad)), Err(LoadErr::BadName), "{bad:?}");
        }
        assert_eq!(load(10_000, &[]), Err(LoadErr::NoMain));
        assert_eq!(load(10_000, &named("a.lua")[1..]), Err(LoadErr::NoMain));
    }

    #[test]
    fn sources_must_leave_a_heap() {
        let cells = MIN_HEAP / CELL;
        let one = (RECORD + MAIN.name.len() + MAIN.text.len()).div_ceil(CELL);
        assert_eq!(load(0, &[MAIN]), Err(LoadErr::TooBig));
        assert_eq!(load(cells + one - 1, &[MAIN]), Err(LoadErr::TooBig));
        assert_eq!(load(cells + one, &[MAIN]), Ok(()));
        let text = &vec![b' '; MAX_BLOCK][..];
        let big = Source { text, ..MAIN };
        assert_eq!(
            load(MAX_BLOCK, &[big]),
            Err(LoadErr::TooBig),
            "1 MiB at most is used"
        );
    }

    #[test]
    fn sources_are_found_again() {
        let src = [
            Source {
                name: "a.lua",
                text: b"",
            },
            MAIN,
            Source {
                name: "b.lua",
                text: &[7; 300],
            },
        ];
        let mut block = vec![u64::MAX; 10_000];
        let app = App::load(&mut block, &src, 1).expect("fits");
        for s in src {
            assert_eq!(app.sources.find(s.name.as_bytes()), Some(s.text));
        }
        let whole = app.sources.0.to_vec();
        // The same in pieces of any size, also when it is finished early.
        for (max, steps) in [(0, 400), (1, 400), (7, 400), (300, 400), (1, 5)] {
            let mut block = vec![u64::MAX; 10_000];
            let mut l = App::begin(&mut block, &src, 1).expect("fits");
            let mut n = 0;
            while n < steps && l.step(max) {
                n += 1;
            }
            assert!(n <= steps.min(308), "{n}");
            assert_eq!(l.finish().sources.0, whole);
        }
        for no in [&b"c.lua"[..], b"", b"a", &[0; 300]] {
            assert_eq!(app.sources.find(no), None);
        }
    }

    /// Notes the calls and gives set answers.
    struct Asked(Vec<(u16, usize)>, Result<Reply, Stopped>);

    impl Host for Asked {
        fn now_ms(&self) -> u64 {
            0
        }
        fn log(&mut self, _: &[u8]) {}
        fn wait(&mut self, _: Option<u64>) -> Wait {
            Wait::Stop
        }
        fn text(&mut self, _: &mut [u8], _: i32, _: i32, _: &str, _: u16) -> Option<Region> {
            None
        }
        fn present(&mut self, _: &[u8], _: bool, _: &Changed) -> Result<u32, PresentErr> {
            Err(PresentErr::Screen)
        }
        fn call(&mut self, op: u16, len: usize) -> Result<Reply, Stopped> {
            self.0.push((op, len));
            self.1
        }
    }

    /// One call of an app, with or without a mailbox: its result and what reached the host.
    fn call(
        with_mailbox: bool,
        len: usize,
        answer: Result<Reply, Stopped>,
    ) -> (Result<Reply, Stopped>, Vec<(u16, usize)>) {
        let mut host = Asked(Vec::new(), answer);
        let mut cells = vec![0; MIN_HEAP / CELL];
        let mut rt = Rt {
            heap: Heap::new(Block::new(&mut cells)),
            host: &mut host,
            sources: Sources(&[]),
            permissions: Permissions::default(),
            picture: None,
            mailbox: with_mailbox.then(ffi::mailbox_without_memory),
            changed: Changed::new(),
            shown: false,
            needs_full: true,
            event_first: false,
            timers: Timers::new(),
            listens: false,
            pages: Pages::default(),
            news: false,
            asking: false,
            random: 0,
            error: heapless::String::new(),
        };
        let got = rt.call(0x0401, len);
        (got, host.0)
    }

    #[test]
    fn the_lengths_of_a_call_are_clamped_both_ways() {
        let ok = |len| Ok(Reply { status: 0, len });
        assert_eq!(call(true, 5, ok(7)), (ok(7), vec![(0x0401, 5)]));
        assert_eq!(
            call(true, usize::MAX, ok(usize::MAX)),
            (ok(REPLY_MAX), vec![(0x0401, REQUEST_MAX)])
        );
    }

    #[test]
    fn a_stop_ends_a_call() {
        let (got, asked) = call(true, 0, Err(Stopped));
        assert_eq!((got, asked.len()), (Err(Stopped), 1));
    }

    #[test]
    fn without_a_mailbox_there_is_nothing_to_ask() {
        let none = Reply {
            status: UNSUPPORTED,
            len: 0,
        };
        assert_eq!(call(false, 5, Err(Stopped)), (Ok(none), vec![]));
    }
}
