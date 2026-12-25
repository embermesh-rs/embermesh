//! Decides when a receive transfer needs a software STOP (EmberMesh patch 4, PATCHES.md).
//!
//! The nRF54L frame timeout counter misses a byte that is already being received when RX is
//! started by software after a transfer that ended by MAXCNT (no STOP). If that is the last byte
//! of a burst, the transfer never ends, and the byte stays undelivered until the next one.
//!
//! The interrupt handler marks such a transfer as watched. The reader, when it has nothing to
//! return, then looks at RXDRDY after two windows, each longer than the frame timeout and one
//! byte. A byte in the first window and none in the second, with the transfer still running, is
//! the missed timeout, or one whose STOP is still running (a second STOP then showed no effect).
//! Any later byte starts the counter normally. An empty transfer is never stopped: a STOP takes
//! about 0.5 ms, and bytes that arrive in that time can be lost.
//!
//! No hardware access here, so that the logic can be tested on a host.

/// The FRAMETIMEOUT register value, in bit times.
pub(crate) const FRAME_TIMEOUT_BITS: u16 = 0x10;

/// The longest frame: start, 8 data, parity and 2 stop bits.
const MAX_FRAME_BITS: u32 = 12;

/// Length of one window, in bit times.
const WINDOW_BITS: u32 = 2 * FRAME_TIMEOUT_BITS as u32;

const _: () = assert!(WINDOW_BITS > FRAME_TIMEOUT_BITS as u32 + MAX_FRAME_BITS);

/// Length of one window in microseconds, rounded up, for a BAUDRATE register value
/// (baud rate * 2^32 / 16 MHz, so one bit takes 2^28 / BAUDRATE microseconds).
pub(crate) const fn window_us(baudrate: u32) -> u64 {
    let baudrate = if baudrate == 0 { 1 } else { baudrate };
    ((WINDOW_BITS as u64) << 28).div_ceil(baudrate as u64)
}

/// Set in a transfer id when the transfer is watched. The other bits count transfers.
const WATCHED: u32 = 1;

/// The id of the transfer that follows `transfer`; it is watched if `transfer` ended by MAXCNT.
pub(crate) const fn next_transfer(transfer: u32, ended_by_maxcnt: bool) -> u32 {
    (transfer & !WATCHED).wrapping_add(2) | ended_by_maxcnt as u32
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// Nothing to watch, or the decision is made.
    Idle,
    /// Until the deadline, any byte may be the one the counter missed.
    First(u64),
    /// Until the deadline, a new byte shows that the counter runs.
    Second(u64),
}

/// What the reader has to do now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Step {
    /// Wait for the waker only.
    Idle,
    /// Look again at this time.
    Wait(u64),
    /// Clear RXDRDY and look again at this time.
    ClearAndWait(u64),
    /// Stop the transfer: it holds at least one byte and has not ended by itself.
    Stop,
}

/// The reader's progress through the windows of one transfer.
///
/// It must outlive a single `fill_buf` future: once RXDRDY is cleared, only this value knows
/// that a byte was seen.
#[derive(Debug)]
pub(crate) struct RxWatch {
    transfer: u32,
    phase: Phase,
}

impl RxWatch {
    pub(crate) const fn new() -> Self {
        Self {
            transfer: 0,
            phase: Phase::Idle,
        }
    }

    /// Advances the watch.
    ///
    /// Call it, and act on the result, in one critical section and only while DMA.RX.END is not
    /// pending, so that `transfer` (the id of the running transfer) cannot change in between.
    /// `now` and `window` are in the same unit; `now` must be read in that critical section too.
    pub(crate) fn step(&mut self, transfer: u32, rxdrdy: bool, now: u64, window: u64) -> Step {
        if self.transfer != transfer {
            self.transfer = transfer;
            self.phase = if transfer & WATCHED != 0 {
                Phase::First(now + window)
            } else {
                Phase::Idle
            };
        }
        match self.phase {
            Phase::Idle => Step::Idle,
            Phase::First(at) | Phase::Second(at) if now < at => Step::Wait(at),
            Phase::First(_) if rxdrdy => {
                let at = now + window;
                self.phase = Phase::Second(at);
                Step::ClearAndWait(at)
            }
            Phase::Second(_) if !rxdrdy => {
                self.phase = Phase::Idle;
                Step::Stop
            }
            Phase::First(_) | Phase::Second(_) => {
                self.phase = Phase::Idle;
                Step::Idle
            }
        }
    }
}
