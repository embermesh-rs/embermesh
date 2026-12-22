//! Runs an app on a thread of its own with a time limit, as the firmware does, and a [`Host`] that
//! plays a script of events and records what the app does. For tests, the fuzzer and tools.

use std::boxed::Box;
use std::collections::VecDeque;
use std::ptr::NonNull;
use std::string::String;
use std::sync::Arc;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};
use std::vec;
use std::vec::Vec;

use crate::gfx::{self, Changed, Region};
use crate::heap::CELL;
use crate::host::{Event, Host, LogRing, PresentErr, Wait};
use crate::vm::{
    App, DEFAULT_BLOCK, End, LoadErr, Permissions, Picture, Source, StackLimits, StopFlag,
};

/// An app that has not ended this long after its stop is stuck: the process ends.
pub const GRACE: Duration = Duration::from_secs(2);

/// How to run an app.
#[derive(Clone, Debug)]
pub struct Options {
    /// Bytes in its block.
    pub block: usize,
    /// It is stopped when it runs for longer.
    pub limit: Duration,
    /// Thousands of instructions it may run.
    pub fuel: Option<u32>,
    /// What it is allowed.
    pub permissions: Permissions,
    /// Whether the session has a picture.
    pub picture: bool,
    /// Bytes of stack before "C stack overflow".
    pub stack: usize,
    /// The random seed.
    pub seed: u32,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            block: DEFAULT_BLOCK,
            limit: Duration::from_secs(10),
            fuel: None,
            permissions: Permissions { fullscreen: true },
            picture: true,
            stack: 768 * 1024,
            seed: 1,
        }
    }
}

/// How it went.
#[derive(Debug)]
pub struct Ran<H> {
    /// The app's end.
    pub end: End,
    /// The host, back from the app's thread.
    pub host: H,
    /// When the time limit stopped it: how long it took to end after that.
    pub stopped_in: Option<Duration>,
}

/// Runs an app until it ends, and stops it at the time limit. `stop` can also be set by others.
///
/// # Errors
///
/// [`LoadErr`] when the app cannot be loaded.
///
/// # Panics
///
/// When the app's thread panics or cannot be started. An app that does not end within [`GRACE`]
/// after its stop aborts the process: there is no way to end a thread from outside here.
pub fn run<H: Host + Send>(
    src: &[Source],
    options: &Options,
    stop: &StopFlag,
    mut host: H,
) -> Result<Ran<H>, LoadErr> {
    let mut block = vec![0u64; options.block / CELL];
    let app = App::load(&mut block, src, options.seed)?.allow(options.permissions);
    let mut pixels = vec![0u8; gfx::BYTES].into_boxed_slice();
    let picture = options.picture.then(|| picture_in(&mut pixels));
    let (done, ended) = mpsc::channel();
    let host_ref = &mut host;
    let (end, stopped_in) = thread::scope(|s| {
        thread::Builder::new()
            // Beyond the soft limit: the hard one, and room for unoptimised functions.
            .stack_size(options.stack + 512 * 1024)
            .spawn_scoped(s, move || {
                let here = 0u8;
                let soft = (&raw const here).addr().saturating_sub(options.stack);
                let stack = StackLimits {
                    soft,
                    hard: soft.saturating_sub(64 * 1024),
                };
                let end = app.run(host_ref, picture, stack, stop, options.fuel);
                // The receiver waits until this comes, or has aborted.
                let _ = done.send(end);
            })
            .expect("a thread can be started");
        match ended.recv_timeout(options.limit) {
            Ok(end) => return (end, None),
            Err(RecvTimeoutError::Disconnected) => panic!("the app's thread panicked"),
            Err(RecvTimeoutError::Timeout) => {}
        }
        let since = Instant::now();
        stop.set();
        match ended.recv_timeout(GRACE) {
            Ok(end) => (end, Some(since.elapsed())),
            Err(RecvTimeoutError::Disconnected) => panic!("the app's thread panicked"),
            Err(RecvTimeoutError::Timeout) => {
                std::eprintln!("the app is still running {GRACE:?} after its stop");
                std::process::abort()
            }
        }
    });
    Ok(Ran {
        end,
        host,
        stopped_in,
    })
}

/// A picture in memory that outlives the app's run.
#[allow(unsafe_code)]
fn picture_in(pixels: &mut Box<[u8]>) -> Picture {
    assert_eq!(pixels.len(), gfx::BYTES);
    // SAFETY: `gfx::BYTES` zeroed bytes. The only caller, `run`, keeps them until the app's
    // thread has ended, and uses them for nothing else.
    unsafe { Picture::new(NonNull::from(&mut **pixels).cast()) }
}

/// Bytes of the app's output a [`Script`] keeps.
pub const LOG: usize = 64 * 1024;

/// A [`Host`] with a clock of its own that jumps to whatever the app waits for, and events at set
/// times. When neither is left, the app is told to stop.
#[derive(Debug)]
pub struct Script {
    /// The time.
    pub now: u64,
    /// What happens when, in order.
    pub events: VecDeque<(u64, Event)>,
    /// The end of the output, as far as it fits.
    pub log: LogRing<LOG>,
    /// What the next calls of `present` return, before all succeed.
    pub refuse: VecDeque<PresentErr>,
    /// The same for single calls: which one (1: the first), in order.
    pub refuse_later: VecDeque<(u32, PresentErr)>,
    /// Calls of `present` so far.
    pub presents: u32,
    /// The pictures shown: whether in full, and the changed regions. The first 1000.
    pub shown: Vec<(bool, Vec<Region>)>,
    /// Text drawn. The first 1000.
    pub drawn: Vec<String>,
    /// The app's stop flag.
    pub stop: Arc<StopFlag>,
    /// Sets the stop flag in the middle of the `n`th call from now (1: the next).
    pub stop_in_call: Option<u32>,
    /// How often code of the app was started: main and each handler.
    pub callbacks: u32,
    /// Sets the stop flag when code of the app starts for the `n`th time.
    pub stop_at_callback: Option<u32>,
    /// How often the app waited.
    pub waits: u32,
    /// Milliseconds the clock moves on with every callback, for the time it takes.
    pub callback_ms: u64,
    /// Calls the app made after its stop flag was set.
    pub calls_after_stop: u32,
}

impl Script {
    /// Nothing happens, and everything works.
    pub fn new(stop: &Arc<StopFlag>) -> Self {
        Self {
            now: 1000,
            events: VecDeque::new(),
            log: LogRing::new(),
            refuse: VecDeque::new(),
            refuse_later: VecDeque::new(),
            presents: 0,
            shown: Vec::new(),
            drawn: Vec::new(),
            stop: Arc::clone(stop),
            stop_in_call: None,
            callbacks: 0,
            stop_at_callback: None,
            waits: 0,
            callback_ms: 0,
            calls_after_stop: 0,
        }
    }

    /// The output so far, and forgets it.
    pub fn take_log(&mut self) -> String {
        let mut out = vec![0; self.log.len()];
        self.log.pop(&mut out);
        String::from_utf8_lossy(&out).into_owned()
    }

    fn called(&mut self) {
        if self.stop.is_set() {
            self.calls_after_stop += 1;
        }
        if let Some(n) = &mut self.stop_in_call {
            *n -= 1;
            if *n == 0 {
                self.stop_in_call = None;
                self.stop.set();
            }
        }
    }
}

impl Host for Script {
    fn now_ms(&self) -> u64 {
        self.now
    }

    fn callback_start(&mut self) {
        self.called();
        self.callbacks += 1;
        self.now += self.callback_ms;
        if self.stop_at_callback == Some(self.callbacks) {
            self.stop.set();
        }
    }

    fn log(&mut self, text: &[u8]) {
        self.called();
        self.log.push(text);
    }

    fn wait(&mut self, until_ms: Option<u64>) -> Wait {
        self.called();
        self.waits += 1;
        if self.stop.is_set() {
            return Wait::Stop;
        }
        let next = self.events.front().map(|e| e.0);
        match (next, until_ms) {
            (None, None) => Wait::Stop,
            (Some(at), until) if until.is_none_or(|u| at.max(self.now) <= u.max(self.now)) => {
                self.now = self.now.max(at);
                self.events
                    .pop_front()
                    .map_or(Wait::Stop, |(_, e)| Wait::Event(e))
            }
            (_, until) => {
                self.now = self.now.max(until.unwrap_or(0));
                Wait::Due
            }
        }
    }

    fn text(&mut self, pic: &mut [u8], x: i32, y: i32, s: &str, color: u16) -> Option<Region> {
        self.called();
        if self.drawn.len() < 1000 {
            self.drawn.push(s.into());
        }
        // Boxes of 6x8 pixels stand for the glyphs.
        let w = i32::try_from(s.chars().count()).unwrap_or(i32::MAX);
        gfx::fill(pic, x, y, w.saturating_mul(6), 8, color)
    }

    fn present(&mut self, pic: &[u8], full: bool, changed: &Changed) -> Result<u32, PresentErr> {
        self.called();
        assert_eq!(pic.len(), gfx::BYTES);
        if self.stop.is_set() {
            return Err(PresentErr::Stopped);
        }
        self.presents += 1;
        if let Some(e) = self.refuse.pop_front() {
            return Err(e);
        }
        if let Some((_, e)) = self.refuse_later.pop_front_if(|r| r.0 == self.presents) {
            return Err(e);
        }
        if self.shown.len() < 1000 {
            self.shown.push((full, changed.rects().to_vec()));
        }
        Ok(if full {
            Region::FULL.area()
        } else {
            changed.rects().iter().map(Region::area).sum()
        })
    }
}
