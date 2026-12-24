//! `ui shot` of the update bench (feature `ota-bench`; bench only, never in an image for use): a
//! picture of what the UI draws, over the USB console, for a person or a script that cannot see
//! the panel. The rules, the coding and the transfer are in `em_ui::shot` (tested on the host);
//! this file renders the strips, owns the memory and writes to the console.
//!
//! - **What it shows.** What [`Ui::draw`] renders from the UI's state: not the panel, the
//!   backlight or the keyboard light. It is the same call the panel's own drawing makes
//!   (`ui_task::render`), so the pixels are those that go to the panel.
//! - **Nothing changes.** The picture is drawn from `&Ui`: the UI state, its dirty rectangles and
//!   the panel are not touched, and the SPI bus the panel shares is not used at all.
//! - **One state.** The UI task renders all strips in one turn. It is the only task that changes
//!   the UI, and it yields between strips without feeding the UI, so every strip shows the same
//!   state; no restart is needed. (Input that arrives meanwhile waits in the input queue.)
//! - **Not blocking.** The strips (12 rows of 320 pixels, 7.5 KiB) are drawn one at a time with a
//!   yield between them, about as long as a full repaint of the panel without the bus. The coded
//!   picture is held in the heap (the PSRAM) in a buffer of [`MAX_RLE`](em_ui::shot::MAX_RLE)
//!   bytes, reserved for the time a picture is held. Lines go out in steps of a few per UI turn,
//!   when the console's output queue has room; the UI loop turns every [`PUMP_MS`] while lines
//!   are due.
//! - **A host that does not read.** With no room in the output queue for `STALL_MS` the transfer
//!   stops and the picture is dropped (it is asked for again with a new `ui shot`). A held
//!   picture is dropped after `HOLD_MS` without use, after `MAX_AGE_MS` whatever is asked, with
//!   `ui shot done`, and as soon as the UI shows a page that is refused. The timers are in
//!   `em_ui::shot::Hold`.
//! - **Refusals.** Checked first, before anything is rendered (`Ui::shot_gate`): a page or dialog
//!   that can show a secret gets a one-line reply and no picture. The refusal, a failure and the
//!   cut of a transfer that meets a refused page are lines like the picture's own, written when
//!   the console has room for them. The picture shows whatever the allowed pages show: messages,
//!   contact names and positions, and anything typed or received, a password somebody wrote in a
//!   chat included.
//!
//! The console commands are in `sd_console` (`ui shot`, `ui shot resend <list>`, `ui shot done`).

extern crate alloc;

use core::cell::RefCell;
use core::sync::atomic::{AtomicBool, Ordering};

use alloc::vec::Vec;
use em_app::link::UsbConsole;
use em_ui::Ui;
pub use em_ui::shot::Request;
use em_ui::shot::{self, Dropped, Hold, STRIP_BYTES, STRIPS, ShotError};
use embassy_sync::blocking_mutex::Mutex;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_time::Instant;
use embermesh::link::Console;
use log::{info, warn};
use zeroize::Zeroize as _;

/// Wait of the UI loop while lines are due, ms.
pub const PUMP_MS: u32 = 10;
/// Lines written in one UI turn at most.
const LINES_PER_TURN: u16 = 12;
/// Requests taken in one UI turn at most (a picture is rendered for each `ui shot`); the rest
/// wait for the next turn, after the lines are pumped and the UI has run.
const REQUESTS_PER_TURN: usize = 2;

static REQUESTS: Mutex<CriticalSectionRawMutex, RefCell<heapless::Deque<Request, 4>>> =
    Mutex::new(RefCell::new(heapless::Deque::new()));

/// A picture is held (the console answers a resend without one at once).
static HELD: AtomicBool = AtomicBool::new(false);

/// Queues a request for the UI task; `false` when the queue is full.
pub fn request(r: Request) -> bool {
    REQUESTS.lock(|q| q.borrow_mut().push_back(r).is_ok())
}

/// Whether the UI task holds a picture that can be asked for again.
pub fn held() -> bool {
    HELD.load(Ordering::Acquire)
}

fn next_request() -> Option<Request> {
    REQUESTS.lock(|q| q.borrow_mut().pop_front())
}

/// The UI task's side: the requests, the clock and the console around [`Hold`], which holds the
/// rules (`em_ui::shot`, tested on the host). This only renders and writes.
#[derive(Debug, Default)]
pub struct ShotTask {
    hold: Hold,
}

impl ShotTask {
    /// No picture.
    pub const fn new() -> Self {
        ShotTask { hold: Hold::new() }
    }

    /// Lines are due: the UI loop turns every [`PUMP_MS`].
    pub fn sending(&self) -> bool {
        self.hold.sending()
    }

    /// The UI task's turn: takes the console's requests, renders a picture, writes due lines.
    pub async fn turn(&mut self, ui: &Ui) {
        for _ in 0..REQUESTS_PER_TURN {
            let Some(r) = next_request() else {
                break;
            };
            let now = Instant::now().as_millis();
            match r {
                Request::Done => self.hold.done(),
                Request::Resend(ranges) => {
                    if self.hold.resend(&ranges, now) == Some(false) {
                        warn!("ota bench: shot: too many resend ranges at once");
                    }
                }
                Request::Shot => self.shot(ui).await,
            }
        }
        let mut con = UsbConsole(&crate::USB);
        let room = con.write_room();
        let mut write = |bytes: &[u8]| con.write(bytes);
        let now = Instant::now().as_millis();
        let gate = ui.shot_gate().map(|_| ());
        match self.hold.turn(now, gate, room, LINES_PER_TURN, &mut write) {
            Some(Dropped::Refused(r)) => {
                info!(
                    "ota bench: shot: the screen moved to a refused page ({})",
                    r.id()
                );
            }
            Some(why) => warn!("ota bench: shot: the picture is dropped ({why:?})"),
            None => {}
        }
        HELD.store(self.hold.held(), Ordering::Release);
    }

    /// A new picture: refused first, rendered only when the page may be shown. The refusal and
    /// the failure are lines like any other, written by [`Hold::turn`] when the console has room.
    async fn shot(&mut self, ui: &Ui) {
        let Some(allowed) = self.hold.begin(ui.shot_gate(), Instant::now().as_millis()) else {
            info!("ota bench: shot refused");
            return;
        };
        let made = render(ui, allowed).await;
        match &made {
            Ok(pic) => info!(
                "ota bench: shot of page {}: {} coded bytes, {} lines",
                pic.page(),
                pic.coded().len(),
                pic.last_seq() + 1
            ),
            Err(e) => warn!("ota bench: shot failed: {e:?}"),
        }
        self.hold.made(made, Instant::now().as_millis());
    }
}

/// A strip buffer that is wiped when it goes: it holds what the screen shows.
struct Wiped(Vec<u8>);

impl Drop for Wiped {
    fn drop(&mut self) {
        self.0.as_mut_slice().zeroize();
    }
}

/// Renders the picture strip by strip, yielding to the other tasks between strips. `ui` is
/// borrowed for the whole time and only this task changes it, so every strip is of one state.
async fn render(ui: &Ui, allowed: shot::Allowed) -> Result<shot::Picture, ShotError> {
    let mut coder = shot::Builder::new()?;
    let mut strip = Wiped(Vec::new());
    strip
        .0
        .try_reserve_exact(STRIP_BYTES)
        .map_err(|_| shot::BuildError::Memory)?;
    strip.0.resize(STRIP_BYTES, 0);
    for i in 0..STRIPS {
        shot::draw_strip(ui, i, &mut strip.0);
        coder.push(&strip.0)?;
        embassy_futures::yield_now().await;
    }
    Ok(coder.finish(allowed.page)?)
}
