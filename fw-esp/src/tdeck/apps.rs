//! Lua apps on the T-Deck (feature `lua-apps`): one app at a time, on a thread of its own, that can
//! always be stopped.
//!
//! This module has everything about a running app but its screen, which is in
//! [`super::app_screen`]: its memory, its thread, the queues between the two threads, and the
//! arbiter that keeps apps and the WiFi apart ([`crate::pure::app_gate`]). The interpreter is the
//! crate `em-lua`.
//!
//! # The app's thread
//!
//! It runs [`em_lua::vm::App::run`] at priority 0 on core 0, below everything else: the mesh loop,
//! the UI and Bluetooth's tasks run on the main thread, which [`Session::open`] raises to
//! [`MAIN_PRIO`] first, and the radio runs in interrupts. So whenever the main thread runs, the app
//! stands still, wherever it is, and an app that never waits delays nobody.
//!
//! The thread owns nothing of the firmware's: no lock outside a critical section, no allocation of
//! the shared heap, no waker. All its memory is one block, the picture and the mailbox, in PSRAM, and
//! its stack. That is why it can be deleted at any instruction.
//!
//! # Calls
//!
//! What an app asks the firmware goes through the mailbox, and [`CALLS`] says whose turn it is there:
//! the app's thread gives it away with a call and waits; the UI task has it as long as it has the
//! [`Call`], and gives it back with the answer. What an app may ask is decided on the UI task
//! ([`crate::pure::app_run`]). Waiting counts as the app's own time.
//!
//! # In the background
//!
//! When the user leaves an app that may go on, its session stays as it is and [`set_back`] tells its
//! thread. From then on the thread lets time pass before each callback and each call
//! ([`crate::pure::app_back::Pace`]), in short sleeps that end when the app has to stop or is in front
//! again. A picture goes nowhere: the thread answers it itself. So an app that calls without pause wakes
//! the UI task ten times a second at most. What it may still do is decided on the UI task, as in front.
//!
//! # The trackball and the keys
//!
//! They are watched in tasks of their own ([`super::input`]), which only say what has happened. They go by
//! what the UI task has last said is before the user ([`see`]), and the UI task decides, between two of
//! its turns, whether the app closes or is left.
//!
//! # Stopping
//!
//! Only the UI task stops an app ([`Session::close`]), and it is also the only reader of the app's
//! picture and mailbox. It sets the stop flag, waits [`GRACE_MS`] for the app to end by itself, and then
//! deletes the thread. Nothing the app does can make that take longer: its requests to show a
//! picture are not served any more, and its output is not taken before the thread is gone.
//!
//! # What an app can pretend
//!
//! An app may draw only with the permission `fullscreen`, and then on the whole screen, the top bar
//! included. So it can imitate any page of the device, one that asks for a PIN for example. The
//! firmware does not prevent that: whoever allows an app the screen must be told. Without the
//! permission the runtime refuses every drawing, and the UI task shows none. The page before the
//! first picture, the frame of a page or dialog that the app describes, the page about an app's end
//! and the log are the firmware's, and mark what comes from the app.
//!
//! # The log
//!
//! What an app prints can be anything it has read, a message too. Only that of the apps built into the
//! bench image goes to the log. Of an app from the card the log has the number of bytes and the kind of
//! its end, never its output, its name or the text of its error.
//!
//! # Memory
//!
//! A thread needs [`STACK`] bytes of internal memory in one piece. Nothing is held while no app runs,
//! because Bluetooth and the WiFi need that memory and most people have no apps. esp-rtos allocates
//! its stacks itself and panics when it cannot, so [`Thread::create`] first tries whether the memory
//! can be had, in the critical section that creates the thread: nobody can take it in between. If it
//! cannot, the app does not open and the user reads why.
//!
//! All else that is large is on the heap, whose first region is the PSRAM, and only while an app runs:
//! the app's [`Space`] and what the two threads hand to each other ([`Exchange`]). No interrupt
//! touches any of it, and no thread runs while the flash is written.

// Raw memory for an app, a thread that the scheduler deletes, and what the two share. Every block
// says why it holds.
#![allow(unsafe_code)]

extern crate alloc;

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;
use core::alloc::Layout;
use core::cell::{Cell, RefCell, UnsafeCell};
use core::ffi::c_void;
use core::mem::ManuallyDrop;
use core::ptr::{NonNull, null_mut};
use core::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicUsize, Ordering};

use em_lua::gfx::{self, Changed, Region};
use em_lua::host::{Event, Host, LogRing, PresentErr, Reply, Stopped, Wait};
use em_lua::vm::{
    App, DEFAULT_BLOCK, End, LoadErr, MAX_BLOCK, Mailbox, Permissions, Picture, Source,
    StackLimits, StopFlag,
};
use embassy_sync::blocking_mutex::Mutex;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::signal::Signal;
use embassy_time::{Duration, Instant, with_timeout};
use esp_alloc::MemoryCapability;
use log::{debug, error, info};
use meshcore::rng::Rng as _;

use super::app_shelf::is_halting;
use super::app_times::{self, What};
use super::main_load;
use crate::handheld::wifi::GUARD_OFFSET;
pub use crate::pure::app_back::Why;
use crate::pure::app_back::{Ball, LogGap, Pace, Sight, rest_ms};
use crate::pure::app_call::{Call, Line};
use crate::pure::app_events::{Events, Lines};
use crate::pure::app_gate::{Gate, State};
use crate::pure::app_limit::Turn;
use crate::pure::net_limits;

/// The app's stack.
const STACK: usize = 24 * 1024;
/// What the thread's first frame takes at the top of the stack, with what esp-rtos puts above it, at
/// most.
const TOP_FRAME: usize = 512;
/// The distance kept from the stack's end as computed from the first frame: past the guard word
/// that esp-rtos watches there, wherever in [`TOP_FRAME`] the frame is.
const END_GAP: usize = GUARD_OFFSET + 4 + TOP_FRAME;
/// The stack that interrupts may need on top of the app's, because they run on the stack they
/// interrupt. The figures are the frames of the longest call chains in the image, added up:
///
/// - one of level 1 (Bluetooth's controller, the scheduler): 256 bytes of registers and at most
///   0.8 KiB;
/// - and in that one of level 2, the radio's executor: 256 bytes of registers, 0.2 KiB for the
///   executor, and at most 3.7 KiB for the radio's task (the GPS's task there needs less).
///
/// Nothing uses level 3, and esp-hal binds no handler above it.
const INTERRUPTS: usize = 5 * 1024 + 512;
/// With less free stack than this a call in the app is an error ("C stack overflow"). A function
/// that is called right above it does not check again: `em-lua` needs at most 5.8 KiB for one, and
/// there is 1.2 KiB to spare.
const SOFT_MARGIN: usize = INTERRUPTS + 7 * 1024;
/// With less than this, the error comes without a message handler. All that runs below it is what
/// raises the error.
const HARD_MARGIN: usize = INTERRUPTS + 4 * 1024;
/// What untouched stack holds.
const PAINT: u32 = 0x10AD_57AC;
/// The main thread's priority while an app runs (as with the WiFi's thread).
const MAIN_PRIO: usize = 3;
/// The app's: the lowest there is.
const APP_PRIO: u32 = 0;
/// How long an app has to end by itself after its stop.
const GRACE_MS: u64 = 200;
/// How often a waiting app looks for events, at the least.
const WAIT_STEP_MS: u64 = 10;
/// The same in the background, where nothing is urgent.
const WAIT_BACK_MS: u64 = crate::pure::app_back::WAIT_STEP_MS;
/// How often an app looks whether its picture was shown.
const PRESENT_STEP_US: u32 = 200;
/// The same for the answer to a call: at first, and at most. Most calls are answered at once; the card
/// and an app that asks too fast take longer.
const CALL_STEP_US: (u32, u32) = (200, 5_000);
/// The most memory for an app that is cleared in one go, bytes: the main thread does it.
const CLEAR_PIECE: usize = 64 * 1024;
/// The most of an app's sources that is copied in one go, bytes: the main thread does that too, from
/// one place in the PSRAM to another.
const COPY_PIECE: usize = 32 * 1024;
/// Bytes of output kept for the log.
const LOG: usize = 1024;

// --- opening ---------------------------------------------------------------------------------------

/// An app to open.
#[derive(Clone)]
pub struct OpenRequest {
    /// Its name, for the user.
    pub name: heapless::String<32>,
    /// What the log calls it.
    pub label: &'static str,
    /// It is from the card: what it prints, and the text of its error, can hold what it has read.
    pub from_card: bool,
    /// Its sources: names (`main.lua` and what it requires) and text.
    pub files: Vec<(String, Vec<u8>)>,
    /// Its memory in KiB: 0 for the default, at most 1024.
    pub block_kib: u16,
    /// What the user has allowed this app. Never filled from anything that came with the app.
    pub permissions: Permissions,
}

impl core::fmt::Debug for OpenRequest {
    /// Without the name and the sources.
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let bytes: usize = self.files.iter().map(|(_, text)| text.len()).sum();
        f.debug_struct("OpenRequest")
            .field("label", &self.label)
            .field("files", &self.files.len())
            .field("bytes", &bytes)
            .field("block_kib", &self.block_kib)
            .field("permissions", &self.permissions)
            .finish_non_exhaustive()
    }
}

/// Why an app did not open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpenErr {
    /// The WiFi has the memory.
    WifiOn,
    /// There is no memory for its block, its picture or its thread.
    NoMemory,
    /// Its sources cannot be loaded.
    Load(LoadErr),
    /// The device is about to restart or to switch off.
    Halting,
}

/// How an app's closing went.
#[derive(Clone, Debug)]
pub struct Closed {
    /// How it ended; `None` when its thread was deleted before it did.
    pub end: Option<End>,
    /// The thread was deleted while the app ran.
    pub forced: bool,
    /// The least stack that was ever free, bytes (`None`: the thread never ran).
    pub stack_left: Option<usize>,
}

/// The next app to open.
static OPEN: Signal<CriticalSectionRawMutex, OpenRequest> = Signal::new();
/// Something happened that the UI task has to look at. Raised on both threads.
static WAKE: Signal<CriticalSectionRawMutex, ()> = Signal::new();
/// The trackball was held, or a key that does the same was pressed.
static HELD: AtomicBool = AtomicBool::new(false);

/// It was a key that did it. The press of the trackball is an input of its own, which lights a dark screen; a
/// key that closes an app goes no further than here.
static KEYED: AtomicBool = AtomicBool::new(false);

/// Asks the UI task to open an app. A request it has not seen yet is replaced; one that comes while
/// an app runs is dropped.
pub fn open(request: OpenRequest) {
    OPEN.signal(request);
    WAKE.signal(());
}

/// The app that was asked for, once.
pub(super) fn take_open() -> Option<OpenRequest> {
    OPEN.try_take()
}

/// The user held the trackball, or pressed a key that does the same: closes the app that runs, if any.
pub fn hold() {
    HELD.store(true, Ordering::Release);
    WAKE.signal(());
}

/// [`hold`], for a key that does the same.
pub(super) fn hold_by_key() {
    KEYED.store(true, Ordering::Release);
    hold();
}

/// Whether [`hold_by_key`] was called for this app, once.
pub(super) fn take_keyed() -> bool {
    KEYED.swap(false, Ordering::AcqRel)
}

/// What the user has before them, as the UI task has last said.
static SIGHT: Mutex<CriticalSectionRawMutex, Cell<Sight>> = Mutex::new(Cell::new(Sight::NONE));
/// What the held trackball asks of the UI task.
static BALL: Mutex<CriticalSectionRawMutex, RefCell<Ball>> = Mutex::new(RefCell::new(Ball::new()));
/// The user has left the app: its thread lets time pass.
static BACK: AtomicBool = AtomicBool::new(false);

/// The UI task says what the user has before them now. Nothing may wait between a change of that and this.
pub(super) fn see(s: Sight) {
    SIGHT.lock(|c| c.set(s));
}

/// What the user has before them, for the trackball and the keys.
pub(super) fn sight() -> Sight {
    SIGHT.lock(Cell::get)
}

/// Calls `f` with what the trackball asks. The UI task looks at it after a change.
pub(super) fn ball<T>(f: impl FnOnce(&mut Ball) -> T) -> T {
    BALL.lock(|b| f(&mut b.borrow_mut()))
}

/// The app is in the background from now on, or in front again.
pub(super) fn set_back(on: bool) {
    BACK.store(on, Ordering::Release);
}

/// Closes the app that runs, if any, and has it do nothing more until then. On the main thread.
pub(super) fn stop() {
    STOP.flag().set();
    hold();
}

/// Has the UI task look after the apps now.
pub(super) fn nudge() {
    WAKE.signal(());
}

/// Completes when there is something for the UI task to look at.
pub(super) async fn wake() {
    WAKE.wait().await;
}

// --- memory ----------------------------------------------------------------------------------------

/// A piece of the heap, given back when dropped.
struct Block {
    ptr: NonNull<u8>,
    layout: Layout,
}

// SAFETY: it is the only owner of its memory, and the heap takes blocks back on any thread.
unsafe impl Send for Block {}

impl Block {
    /// `size` bytes from the internal memory or the PSRAM, with whatever is in them.
    fn new(from: MemoryCapability, size: usize) -> Option<Self> {
        let layout = Layout::from_size_align(size, 16)
            .ok()
            .filter(|l| l.size() > 0)?;
        // SAFETY: the heap's own call, with a layout that is not empty.
        let ptr = NonNull::new(unsafe { esp_alloc::HEAP.alloc_caps(from.into(), layout) })?;
        Some(Self { ptr, layout })
    }

    /// `size` zero bytes of PSRAM, for an app: it never sees what was in them before. Lets the other
    /// tasks run in between.
    async fn for_app(size: usize) -> Option<Self> {
        let block = Self::new(MemoryCapability::External, size)?;
        for at in (0..size).step_by(CLEAR_PIECE) {
            let n = CLEAR_PIECE.min(size - at);
            // SAFETY: `at + n` is at most `size`, with which it was just allocated, and nobody else
            // has it.
            unsafe { block.ptr.add(at).write_bytes(0, n) };
            embassy_futures::yield_now().await;
        }
        Some(block)
    }
}

impl Drop for Block {
    fn drop(&mut self) {
        use core::alloc::GlobalAlloc as _;
        // SAFETY: allocated in `new` with this layout, and given back only here.
        unsafe { esp_alloc::HEAP.dealloc(self.ptr.as_ptr(), self.layout) }
    }
}

/// The bytes esp-rtos allocates for the app's stack, by its own formula.
const STACK_BLOCK: usize = net_limits::rtos_stack_bytes(
    STACK,
    GUARD_OFFSET,
    matches!(env!("EM_RTOS_DEBUG_BUILD").as_bytes(), b"1"),
);
/// esp-rtos's record of a thread, generously.
const TASK_RECORD: usize = 1024;

/// Whether a thread's internal memory can be had now, by taking it and giving it back.
pub(super) fn thread_fits() -> bool {
    let internal = |size| Block::new(MemoryCapability::Internal, size);
    // Both at once, in the order in which esp-rtos takes them.
    let stack = internal(STACK_BLOCK);
    let record = internal(TASK_RECORD);
    stack.is_some() && record.is_some()
}

/// The arbiter between apps and the WiFi.
static GATE: Mutex<CriticalSectionRawMutex, RefCell<Gate>> = Mutex::new(RefCell::new(Gate::new()));

fn gate<T>(f: impl FnOnce(&mut Gate) -> T) -> T {
    GATE.lock(|g| f(&mut g.borrow_mut()))
}

/// Who has the internal memory.
pub fn state() -> State {
    gate(|g| g.state())
}

/// Wakes the WiFi manager when the app it waits for is gone.
static APP_GONE: Signal<CriticalSectionRawMutex, ()> = Signal::new();

/// The WiFi is wanted. `true`: it may start. `false`: an app closes first, and then
/// [`crate::handheld::wifi::resume`] is called. Any thread.
pub fn wifi_request() -> bool {
    let granted = gate(Gate::wifi_request);
    if !granted {
        WAKE.signal(());
    }
    granted
}

/// Completes each time an app is gone that the WiFi was waiting for. For the WiFi manager.
pub async fn gone() {
    APP_GONE.wait().await;
}

/// The WiFi driver does not run and is not about to. Any thread.
pub fn wifi_release() {
    gate(Gate::wifi_release);
}

/// The app's memory is given back (or was never taken): lets a waiting WiFi start.
fn app_closed() {
    if gate(Gate::app_closed) {
        APP_GONE.signal(());
        crate::handheld::wifi::resume();
    }
}

// --- what the two threads share ------------------------------------------------------------------------

/// The app, its picture and its mailbox, on their way to its thread.
struct Job {
    app: App<'static>,
    picture: Picture,
    mailbox: Mailbox,
}

static JOB: Mutex<CriticalSectionRawMutex, RefCell<Option<Job>>> = Mutex::new(RefCell::new(None));

/// What the two threads hand to each other, as far as it is large.
struct Exchange {
    /// To the app.
    events: Events,
    /// What the app prints.
    output: LogRing<LOG>,
    /// The picture the app wants to be shown.
    request: Option<Request>,
    /// How the app ended by itself.
    end: Option<End>,
}

impl Exchange {
    const fn new() -> Self {
        Self {
            events: Events::new(),
            output: LogRing::new(),
            request: None,
            end: None,
        }
    }
}

/// There is one from right before an app's thread is created until that is deleted.
static EXCHANGE: Mutex<CriticalSectionRawMutex, RefCell<Option<Box<Exchange>>>> =
    Mutex::new(RefCell::new(None));

/// Runs `f` on the [`Exchange`]. `None` without an app. Never allocates.
fn exchange<T>(f: impl FnOnce(&mut Exchange) -> T) -> Option<T> {
    EXCHANGE.lock(|x| x.borrow_mut().as_deref_mut().map(f))
}

/// The app has ended by itself; [`Exchange::end`] says how. Its thread does nothing any more.
static ENDED: Signal<CriticalSectionRawMutex, ()> = Signal::new();
/// The function of the app that runs; `None` while it waits.
static TURN: Mutex<CriticalSectionRawMutex, Cell<Option<Turn>>> = Mutex::new(Cell::new(None));
/// The lowest painted address of the thread's stack; 0 before it has run.
static STACK_LOW: AtomicUsize = AtomicUsize::new(0);

/// A picture to show. The app waits until [`SERVED`] has the id or it must stop.
#[derive(Debug)]
pub(super) struct Request {
    id: u32,
    pub(super) full: bool,
    pub(super) changed: Changed,
}

/// The id of the last request ever made. Only the app's thread changes it, and no id comes twice.
static ASKED: AtomicU32 = AtomicU32::new(0);
/// The last one answered ...
static SERVED: AtomicU32 = AtomicU32::new(0);
/// ... and the pixels sent, or -1 for a failure.
static SENT: AtomicI32 = AtomicI32::new(0);

/// What the app asks the firmware.
static CALLS: Line = Line::new();

/// The app's stop flag. Each app gets a new one: a flag has no way back.
struct Stop(UnsafeCell<StopFlag>);

// SAFETY: a `StopFlag` is an atomic, which any thread may use. The cell's content is replaced only
// in `renew`, whose callers see to it that nobody uses the flag then.
unsafe impl Sync for Stop {}

impl Stop {
    fn flag(&self) -> &StopFlag {
        // SAFETY: only shared references exist, except in `renew` (see there).
        unsafe { &*self.0.get() }
    }

    /// Puts a new flag in place.
    ///
    /// # Safety
    ///
    /// No app's thread exists, and no reference from [`Stop::flag`] is in use.
    unsafe fn renew(&self) {
        // SAFETY: the caller's.
        unsafe { *self.0.get() = StopFlag::new() }
    }
}

static STOP: Stop = Stop(UnsafeCell::new(StopFlag::new()));

/// The app begins something of its own: the limit counts from now.
fn turn_starts() {
    let turn = main_load::with(Turn::start);
    TURN.lock(|t| t.set(Some(turn)));
}

/// The app waits, or has ended. What the firmware has made it rest since [`turn_starts`], ms.
fn turn_ends() -> u64 {
    TURN.lock(Cell::take).map_or(0, |t| t.rested_ms())
}

/// The firmware makes the app rest, or lets it go on: that is not the app's own time. On either thread: the
/// UI task says it of a call that is open.
pub(super) fn turn_rests(on: bool) {
    main_load::with(|meter, now| {
        TURN.lock(|t| {
            let mut turn = t.get();
            if let Some(turn) = &mut turn {
                if on {
                    turn.rest(meter, now);
                } else {
                    turn.go_on(meter, now);
                }
            }
            t.set(turn);
        });
    });
}

/// Whether the app has been at one thing for too long.
fn overdue() -> bool {
    let turn = TURN.lock(Cell::get);
    turn.is_some_and(|t| main_load::with(|meter, now| t.overdue(meter, now)))
}

/// Hands an event to the app.
pub(super) fn send(ev: Event) {
    exchange(|x| x.events.push(ev));
}

/// Holds the app back, or lets it go on: no event and no timer that is due gets to it meanwhile. It
/// may still run, and make calls. Ends with the app too.
pub(super) fn pause(on: bool) {
    exchange(|x| x.events.hold(on));
}

/// Whether the app is held back: the user is asked something about it, or is about to be.
pub(super) fn paused() -> bool {
    exchange(|x| x.events.held()).unwrap_or(false)
}

/// The app's next picture, if it asks to show one.
pub(super) fn take_request() -> Option<Request> {
    exchange(|x| x.request.take()).flatten()
}

/// The user has left the app: what they did last is not for it. `lift` ends the touch of a finger that is
/// down.
pub(super) fn leave(lift: Option<Event>) {
    exchange(|x| {
        x.events.leave();
        if let Some(lift) = lift {
            x.events.push(lift);
        }
    });
}

/// Answers a request: the pixels sent, `None` for a failure. Nobody reads the picture any more.
pub(super) fn answer(request: &Request, sent: Option<u32>) {
    let sent = sent.map_or(-1, |n| i32::try_from(n).unwrap_or(i32::MAX));
    SENT.store(sent, Ordering::Relaxed);
    SERVED.store(request.id, Ordering::Release);
}

/// Whether the queue to the app takes one more of [`Event::Ui`].
pub(super) fn has_room() -> bool {
    exchange(|x| x.events.room()).unwrap_or(false)
}

/// The call the app has made, once.
pub(super) fn take_call() -> Option<Call> {
    CALLS.take()
}

/// Answers a call, whose reply is in the mailbox.
pub(super) fn answer_call(call: Call, reply: Reply) {
    CALLS.answer(call, reply);
}

// --- the app's thread --------------------------------------------------------------------------------------

/// The device, as the app's thread sees it. Nothing here allocates, takes a lock outside a critical
/// section or can panic.
struct Device {
    pace: Pace,
}

impl Device {
    /// The app's function has ended, or another one begins: what it rested was no work of its own.
    fn turn_over(&mut self) {
        self.pace.rested(turn_ends());
    }

    /// In the background, lets time pass until `until_ms`. Ends early when the app has to stop, or is in
    /// front again. In front it does nothing.
    fn rest(&mut self, until_ms: u64) {
        while BACK.load(Ordering::Acquire)
            && !STOP.flag().is_set()
            && let Some(ms) = rest_ms(self.now_ms(), until_ms)
        {
            esp_radio_rtos_driver::usleep(ms as u32 * 1000);
        }
    }

    /// The rest before a call or a picture in the background, which the app does not pay for.
    fn rest_to_serve(&mut self) {
        if BACK.load(Ordering::Acquire) {
            let at = self.pace.serve(self.now_ms());
            turn_rests(true);
            self.rest(at);
            turn_rests(false);
        }
    }

    fn next(&mut self, until_ms: Option<u64>) -> Wait {
        loop {
            // Before an event is taken: what comes meanwhile waits with it, or is taken back.
            self.rest(self.pace.next_ms());
            if STOP.flag().is_set() {
                return Wait::Stop;
            }
            let step = if BACK.load(Ordering::Acquire) {
                WAIT_BACK_MS
            } else {
                WAIT_STEP_MS
            };
            let (ev, held) =
                exchange(|x| (x.events.pop(), x.events.held())).unwrap_or((None, false));
            if let Some(ev) = ev {
                return Wait::Event(ev);
            }
            let until_ms = until_ms.filter(|_| !held);
            let left = match until_ms.map(|t| t.saturating_sub(self.now_ms())) {
                Some(0) => return Wait::Due,
                Some(ms) => ms.min(step),
                None => step,
            };
            esp_radio_rtos_driver::usleep(left as u32 * 1000);
        }
    }
}

impl Host for Device {
    fn now_ms(&self) -> u64 {
        Instant::now().as_millis()
    }

    /// `main.lua` or a handler begins.
    fn callback_start(&mut self) {
        self.turn_over();
        if self.pace.another(self.now_ms()) {
            self.rest(self.pace.next_ms());
            self.pace.begins(self.now_ms());
        }
        turn_starts();
    }

    fn log(&mut self, text: &[u8]) {
        exchange(|x| x.output.push(text));
    }

    fn wait(&mut self, until_ms: Option<u64>) -> Wait {
        self.turn_over();
        self.pace.waits(self.now_ms());
        let what = self.next(until_ms);
        self.pace.works(self.now_ms());
        // The runtime works on: it may collect garbage or send the picture.
        turn_starts();
        what
    }

    fn text(&mut self, pic: &mut [u8], x: i32, y: i32, s: &str, color: u16) -> Option<Region> {
        let r = em_ui::app::app_page::draw_app_text(pic, x, y, s, color)?;
        Region::clip(r.x.into(), r.y.into(), r.w.into(), r.h.into())
    }

    fn present(&mut self, _: &[u8], full: bool, changed: &Changed) -> Result<u32, PresentErr> {
        if BACK.load(Ordering::Acquire) {
            // Nobody sees it, and the UI task does not hear of it.
            self.rest_to_serve();
            return if STOP.flag().is_set() {
                Err(PresentErr::Stopped)
            } else {
                Ok(0)
            };
        }
        let id = ASKED.load(Ordering::Relaxed).wrapping_add(1);
        ASKED.store(id, Ordering::Relaxed);
        let request = Request {
            id,
            full,
            changed: changed.clone(),
        };
        exchange(|x| x.request = Some(request));
        WAKE.signal(());
        // There is no time limit: the UI task reads the picture until it answers. After a stop it
        // may still be reading, but nothing draws then.
        loop {
            if STOP.flag().is_set() {
                return Err(PresentErr::Stopped);
            }
            if SERVED.load(Ordering::Acquire) == id {
                return u32::try_from(SENT.load(Ordering::Relaxed)).map_err(|_| PresentErr::Screen);
            }
            esp_radio_rtos_driver::usleep(PRESENT_STEP_US);
        }
    }

    fn call(&mut self, op: u16, len: usize) -> Result<Reply, Stopped> {
        self.rest_to_serve();
        if STOP.flag().is_set() {
            return Err(Stopped);
        }
        let id = CALLS.ask(op, len);
        WAKE.signal(());
        let (mut step, most) = CALL_STEP_US;
        // There is no time limit but that for the app's own time: the mailbox is the UI task's until
        // it answers. After a stop nothing of the app runs that would touch it.
        loop {
            if STOP.flag().is_set() {
                return Err(Stopped);
            }
            if let Some(reply) = CALLS.answer_to(id) {
                return Ok(reply);
            }
            esp_radio_rtos_driver::usleep(step);
            step = (step + step / 4).min(most);
        }
    }
}

/// The app's thread. Its own frame stays small, which [`END_GAP`] counts on: everything large is in
/// functions of their own.
extern "C" fn app_thread(_: *mut c_void) {
    let here = 0u32;
    // The stack is `STACK` bytes and this frame is at its top, so this is above its end and above
    // the guard word there.
    let low = ((&raw const here).addr() - STACK + END_GAP).next_multiple_of(4);
    // SAFETY: `low` is in this thread's stack.
    unsafe { paint_stack(low) };
    STACK_LOW.store(low, Ordering::Release);
    run_job(low);
    // The UI task deletes the thread.
    loop {
        esp_radio_rtos_driver::usleep(1_000_000);
    }
}

/// Fills the free part of the stack this runs on with [`PAINT`], from `low` upwards.
///
/// # Safety
///
/// `low` is a word-aligned address in the stack of the thread that calls this.
#[inline(never)]
unsafe fn paint_stack(low: usize) {
    let here = 0u32;
    // Below this function's frame, which is a few words, and what an interrupt may push meanwhile
    // is gone again before the loop goes on.
    let end = (&raw const here).addr() - 512;
    let mut at = low;
    while at < end {
        // SAFETY: between the caller's `low` and this frame there is only free stack. Aligned.
        unsafe { (at as *mut u32).write_volatile(PAINT) };
        at += 4;
    }
}

/// Runs the app that is waiting in [`JOB`], on a stack whose usable part begins at `low`.
#[inline(never)]
fn run_job(low: usize) {
    let Some(job) = JOB.lock(|j| j.borrow_mut().take()) else {
        return;
    };
    let Job {
        app,
        picture,
        mailbox,
    } = job;
    let limits = StackLimits {
        soft: low + SOFT_MARGIN,
        hard: low + HARD_MARGIN,
    };
    let end = app.run(
        &mut Device {
            pace: Pace::new(Instant::now().as_millis()),
        },
        Some(picture),
        Some(mailbox),
        limits,
        STOP.flag(),
        None,
    );
    let _ = turn_ends();
    exchange(|x| x.end = Some(end));
    ENDED.signal(());
    WAKE.signal(());
}

/// The app's thread, as its owner sees it.
struct Thread(esp_radio_rtos_driver::ThreadPtr);

impl Thread {
    /// Creates it. `None` when there is no memory for it.
    fn create() -> Option<Self> {
        gate(|_| {
            if !thread_fits() {
                return None;
            }
            // SAFETY: the entry point ignores its parameter; what it needs is in statics. Its
            // memory was just taken and given back in this critical section, so the allocations,
            // which would panic otherwise, succeed.
            Some(Self(unsafe {
                esp_radio_rtos_driver::task_create(
                    "app",
                    app_thread,
                    null_mut(),
                    APP_PRIO,
                    Some(0),
                    STACK,
                )
            }))
        })
    }

    /// The least stack that was ever free, bytes.
    fn stack_left(&self) -> Option<usize> {
        let low = STACK_LOW.load(Ordering::Acquire);
        if low == 0 {
            return None;
        }
        let words = (STACK - END_GAP) / 4;
        let free = (0..words)
            // SAFETY: the painted part of a stack that exists as long as `self`: from `low` up to
            // the frames that are in use, which end the count. Aligned words, only read, while the
            // thread stands still.
            .take_while(|i| unsafe { ((low + 4 * i) as *const u32).read_volatile() } == PAINT)
            .count();
        Some(free * 4)
    }

    /// Deletes it, wherever it is. Whether it is really gone.
    fn delete(self) -> bool {
        gate(|_| {
            let before = internal_free();
            // SAFETY: a thread this owner created and nobody has deleted. It is not running: this
            // is the main thread, on the same core, and the other core is never started. It owns
            // nothing of the firmware (see the module documentation), and it is not in a critical
            // section, as it would not have been interrupted there. esp-rtos frees it here and now.
            unsafe { esp_radio_rtos_driver::schedule_task_deletion(Some(self.0)) };
            internal_free() >= before + STACK_BLOCK
        })
    }
}

/// Free internal memory, bytes.
pub fn internal_free() -> usize {
    esp_alloc::HEAP.free_caps(MemoryCapability::Internal.into())
}

// --- a session ------------------------------------------------------------------------------------------------

/// The app's memory in the PSRAM.
struct Space {
    /// Its block. Only the app uses it.
    _block: Block,
    /// Its picture. The app draws into it; the UI task reads it while the app waits for that.
    picture: Block,
    /// Its calls to the firmware. The app uses it, except while a call waits for its answer.
    mailbox: Block,
}

/// An app that runs, or has ended and is not closed yet. Belongs to the UI task.
pub struct Session {
    /// What the log calls the app.
    label: &'static str,
    /// Its output goes to the log. Else it is only counted.
    prints: bool,
    /// The user has allowed it the screen.
    pub(super) may_draw: bool,
    thread: Thread,
    /// Dropped only in [`Session::close`], once the thread is gone. A session that is lost
    /// otherwise loses the memory with it: the thread may still use it.
    space: ManuallyDrop<Space>,
    lines: Lines,
    /// What of its output was lost and is not in the log yet, bytes.
    lost: u32,
    /// How often the log hears of its output in the background.
    gap: LogGap,
}

impl Session {
    /// Opens an app: its `main.lua` starts at once. On the main thread, with no other session.
    ///
    /// # Errors
    ///
    /// See [`OpenErr`]. Everything is given back then.
    pub async fn open(request: OpenRequest) -> Result<Self, OpenErr> {
        // Nothing may wait between this and the new stop flag in `make`: a halt sets the old one.
        if is_halting() {
            return Err(OpenErr::Halting);
        }
        if !gate(Gate::app_open) {
            return Err(OpenErr::WifiOn);
        }
        let made = Self::make(request).await;
        if made.is_err() {
            app_closed();
        }
        made
    }

    async fn make(request: OpenRequest) -> Result<Self, OpenErr> {
        // SAFETY: there is no other session, so no app's thread, and the references to the flag on
        // this thread are used up at once.
        unsafe { STOP.renew() };
        // From here on whatever ends an app ends this one, also before it runs.
        HELD.store(false, Ordering::Release);
        KEYED.store(false, Ordering::Release);
        set_back(false);
        ball(|b| b.up(None));
        let size = match usize::from(request.block_kib) * 1024 {
            0 => DEFAULT_BLOCK,
            n => n.min(MAX_BLOCK),
        };
        // Before the app's own memory, which may be all that is left.
        let handed = Box::new(Exchange::new());
        let block = Block::for_app(size).await.ok_or(OpenErr::NoMemory)?;
        let picture = Block::for_app(gfx::BYTES).await.ok_or(OpenErr::NoMemory)?;
        let mailbox = Block::for_app(Mailbox::BYTES)
            .await
            .ok_or(OpenErr::NoMemory)?;
        let began = Instant::now();
        let sources: Vec<Source> = request
            .files
            .iter()
            .map(|(name, text)| Source { name, text })
            .collect();
        // SAFETY: the block's memory, zeroed and aligned to 16. Only the app uses it from here on,
        // and it is freed after the app is gone: here, if this function fails, or in `close`.
        let cells: &'static mut [u64] =
            unsafe { core::slice::from_raw_parts_mut(block.ptr.cast().as_ptr(), size / 8) };
        let mut seed = [0; 4];
        crate::RNG.rng().fill_bytes(&mut seed);
        let mut loading =
            App::begin(cells, &sources, u32::from_le_bytes(seed)).map_err(OpenErr::Load)?;
        while loading.step(COPY_PIECE) {
            embassy_futures::yield_now().await;
        }
        let app = loading.finish().allow(request.permissions);
        // SAFETY: `gfx::BYTES` zeroed bytes that live as long as the block (see above). Besides the
        // app only `Session::picture` reads them, while the app waits in `present`.
        let picture_ptr = unsafe { Picture::new(picture.ptr) };
        // SAFETY: `Mailbox::BYTES` zeroed bytes that live as long as the block (see above). Besides the
        // app only `Session::mailbox` gives access to them, while a call waits for its answer.
        let mailbox_ptr = unsafe { Mailbox::new(mailbox.ptr) };

        // From here on nothing waits until the UI task has the session. The halt does not know of this app.
        if is_halting() {
            return Err(OpenErr::Halting);
        }
        forget_queues();
        EXCHANGE.lock(|x| *x.borrow_mut() = Some(handed));
        STACK_LOW.store(0, Ordering::Release);
        turn_starts();
        JOB.lock(|j| {
            *j.borrow_mut() = Some(Job {
                app,
                picture: picture_ptr,
                mailbox: mailbox_ptr,
            });
        });
        // Everything on this thread above the app: this is the main thread.
        esp_rtos::CurrentThreadHandle::get().set_priority(MAIN_PRIO);
        let Some(thread) = Thread::create() else {
            // Before the blocks it points into.
            JOB.lock(|j| *j.borrow_mut() = None);
            forget_queues();
            return Err(OpenErr::NoMemory);
        };
        app_times::note(What::Load, began);
        Ok(Self {
            label: request.label,
            prints: cfg!(feature = "lua-bench") && !request.from_card,
            may_draw: request.permissions.fullscreen,
            thread,
            space: ManuallyDrop::new(Space {
                _block: block,
                picture,
                mailbox,
            }),
            lines: Lines::default(),
            lost: 0,
            gap: LogGap::default(),
        })
    }

    /// Why the app has to be closed, if it has to. The UI task asks before it does anything else for
    /// the app. An app that was stopped has ended too, so the stop comes first.
    pub(super) fn over(&self) -> Option<Why> {
        if HELD.load(Ordering::Acquire) {
            Some(Why::Held)
        } else if ENDED.signaled() {
            Some(Why::Ended)
        } else if state() == State::Closing {
            Some(Why::Wifi)
        } else if overdue() {
            Some(Why::TimeLimit)
        } else {
            None
        }
    }

    /// The app's picture, while it waits for the answer to `_request`.
    pub(super) fn picture<'a>(&'a self, _request: &'a Request) -> &'a [u8] {
        // SAFETY: `gfx::BYTES` bytes, written before they were handed out and freed in `close`,
        // which needs the session. The app does not draw before the request is answered, and a
        // caller answers only when it is done with the picture.
        unsafe { core::slice::from_raw_parts(self.space.picture.ptr.as_ptr(), gfx::BYTES) }
    }

    /// The request of `call`, and the room for its reply.
    pub(super) fn mailbox<'a>(&'a mut self, call: &'a Call) -> (&'a [u8], &'a mut [u8]) {
        // SAFETY: `Mailbox::BYTES` bytes, written before they were handed out and freed in `close`,
        // which needs the session. The call is open: it is one of this app's, because
        // `forget_queues` drops those of others, and answering it takes it away, which cannot
        // happen while it is borrowed here. The app does not touch the mailbox before that. Nobody
        // else has a slice of it, as the session is borrowed too.
        unsafe { Mailbox::sides(self.space.mailbox.ptr, call.len) }
    }

    /// Moves at most `max` bytes of the app's output to the log.
    pub(super) fn drain(&mut self, max: usize) {
        // An app that runs for days must not fill the log.
        let quiet = BACK.load(Ordering::Acquire) && !self.gap.take(Instant::now().as_millis());
        self.lost = self.lost.saturating_add(take_lost());
        let lost = if quiet {
            0
        } else {
            core::mem::take(&mut self.lost)
        };
        drain(self.prints.then_some(&mut self.lines), max, lost, quiet);
    }

    /// The app does nothing more from now on. [`Session::close`] follows.
    pub(super) fn stop(&self) {
        STOP.flag().set();
    }

    /// Stops the app and gives its memory back.
    pub async fn close(self, why: Why) -> Closed {
        self.stop();
        // If it does not end in time it is deleted where it is.
        let _ = with_timeout(Duration::from_millis(GRACE_MS), ENDED.wait()).await;
        self.delete(why)
    }

    /// Deletes the app's thread where it is, without telling the app: what [`Session::close`] does
    /// with one that does not end.
    #[cfg(feature = "lua-bench")]
    pub(super) fn kill(self) -> Closed {
        self.delete(Why::Held)
    }

    fn delete(self, why: Why) -> Closed {
        let Self {
            label,
            prints,
            may_draw: _,
            thread,
            mut space,
            mut lines,
            lost,
            gap: _,
        } = self;
        let stack_left = thread.stack_left();
        let gone = thread.delete();
        // It may have ended just before.
        let end = exchange(|x| x.end.take()).flatten();
        // An app whose thread never ran points into the block too.
        JOB.lock(|j| *j.borrow_mut() = None);
        // Not before: an app that prints without end would never let this finish.
        let lost = lost.saturating_add(take_lost());
        drain(prints.then_some(&mut lines), LOG, lost, false);
        forget_queues();
        lines.flush(log_line);
        if !gone {
            // It may still run, in memory that the WiFi or the next app would get.
            error!("apps: a thread was not deleted; restarting");
            crate::chip::boot::reboot();
        }
        // SAFETY: `space` is not used again, and the app that used it is gone with its thread.
        unsafe { ManuallyDrop::drop(&mut space) };
        app_closed();
        let forced = end.is_none();
        info!("apps: \"{label}\" closed ({why:?}, thread deleted while it ran: {forced})");
        Closed {
            end,
            forced,
            stack_left,
        }
    }
}

/// Clears what is on its way between the app and the UI task. There is no app's thread.
fn forget_queues() {
    CALLS.forget();
    ENDED.reset();
    // Given back outside the critical section.
    drop(EXCHANGE.lock(|x| x.borrow_mut().take()));
}

/// A line of the output of an app that is built into the bench image. No other image has the code
/// that logs one.
fn log_line(line: &str) {
    if cfg!(feature = "lua-bench") {
        info!("app| {line}");
    }
}

/// How much of the app's output was lost since the last call, bytes.
fn take_lost() -> u32 {
    exchange(|x| x.output.take_lost()).unwrap_or(0)
}

/// Takes at most `max` bytes of the app's output: to the log, or only counted without `lines`, and not even
/// that when `quiet`. `lost` bytes came before all that is left.
fn drain(mut lines: Option<&mut Lines>, max: usize, lost: u32, quiet: bool) {
    if lost > 0 {
        if let Some(lines) = &mut lines {
            lines.flush(log_line);
        }
        info!("apps: {lost} bytes of output lost");
    }
    let mut buf = [0; 64];
    let mut left = max;
    while left > 0 {
        let part = left.min(buf.len());
        let n = exchange(|x| x.output.pop(&mut buf[..part])).unwrap_or(0);
        if n == 0 {
            break;
        }
        left -= n;
        if let Some(lines) = &mut lines {
            for &b in &buf[..n] {
                lines.push(b, log_line);
            }
        }
    }
    if !quiet && lines.is_none() && left < max {
        debug!("apps: {} bytes of output", max - left);
    }
}
