//! The HFXO request, shared by the users that need the crystal clock: USB while VBUS is present,
//! the GPS UART for each window and the bridge UART while it is open.
//!
//! The high-frequency crystal costs current while it runs, and nothing the firmware does at idle
//! needs it: MPSL starts and stops it itself for the radio and flash timeslots. The USB device
//! needs it for as long as a cable is in, and the UART's baud rate needs it for as long as a GPS
//! window is open (the internal HFINT oscillator is too far off for 115200 baud). nrf-mpsl allows
//! one [`Hfclk`] request at a time, so the users here only set their bit in a mask and
//! [`hfxo_task`] owns the one request: held while any bit is set, released when none is.
//!
//! [`ALWAYS_HELD`] is the fallback switch: `true` makes the task hold the request for the whole
//! run (the firmware's earlier behaviour) whatever the users say. Use it if USB enumeration
//! turns out to depend on a clock that is released too early.

use core::sync::atomic::{AtomicBool, AtomicU8, Ordering};

use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::signal::Signal;
use embassy_time::{Duration, Timer, with_timeout};
use log::warn;
use nrf_sdc::mpsl::{Hfclk, MultiprotocolServiceLayer};

/// Hold the HFXO for the whole run, as the firmware used to, instead of only while VBUS is present or the GPS UART runs.
/// `false` is the power-saving behaviour; flip it to fall back without touching anything else.
pub const ALWAYS_HELD: bool = cfg!(feature = "hfxo-always-held"); // On demand by default: the HFXO is held only for USB and the GPS UART; USB insert/remove was tested on hardware.

/// How long [`acquire`] waits for the oscillator before giving up and returning anyway (the HFXO
/// starts within a millisecond or so; a longer wait means MPSL refused the request).
const START_TIMEOUT: Duration = Duration::from_millis(100);

/// Whoever needs the HFXO.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum User {
    /// The USB device, while VBUS is present.
    Usb = 1,
    /// The GPS UART, for one acquire window.
    Gps = 2,
    /// [`ALWAYS_HELD`].
    Always = 4,
    /// The bridge UART, for as long as it is open (feature `rs232-bridge`).
    Bridge = 8,
}

/// The users that want the clock now, as a bit mask of [`User`].
static WANTED: AtomicU8 = AtomicU8::new(if ALWAYS_HELD { User::Always as u8 } else { 0 });
/// The request is held and the oscillator runs.
static RUNNING: AtomicBool = AtomicBool::new(false);
/// The mask changed.
static CHANGED: Signal<CriticalSectionRawMutex, ()> = Signal::new();

/// A user's claim on the HFXO; the claim ends when it is dropped. One claim per [`User`] at a
/// time: a second claim by the same user shares its bit and ends with the first one dropped.
#[derive(Debug)]
#[must_use = "the HFXO is released when the lease is dropped"]
pub struct Lease(User);

impl Drop for Lease {
    fn drop(&mut self) {
        WANTED.fetch_and(!(self.0 as u8), Ordering::AcqRel);
        CHANGED.signal(());
    }
}

/// Claims the HFXO for `user` and waits until it runs. The claim exists before the first await,
/// so a dropped future releases it. [`User::Usb`] waits as long as it takes (USB on the internal
/// oscillator fails to enumerate until the cable is replugged); the others give up after
/// [`START_TIMEOUT`], logged, and work with what they have. Needs [`hfxo_task`] to be running.
pub async fn acquire(user: User) -> Lease {
    WANTED.fetch_or(user as u8, Ordering::AcqRel);
    let lease = Lease(user);
    CHANGED.signal(());
    let wait_running = async {
        while !RUNNING.load(Ordering::Acquire) {
            Timer::after_millis(1).await;
        }
    };
    if user == User::Usb {
        wait_running.await;
    } else if with_timeout(START_TIMEOUT, wait_running).await.is_err() {
        warn!("HFXO did not start for {user:?}");
    }
    lease
}

/// Whether the oscillator is held and running because of a request (diagnostics).
pub fn running() -> bool {
    RUNNING.load(Ordering::Acquire)
}

/// Owns the MPSL HFXO request: holds it while [`WANTED`] is non-zero. Never returns.
#[embassy_executor::task]
pub async fn hfxo_task(mpsl: &'static MultiprotocolServiceLayer<'static>) -> ! {
    let mut guard: Option<Hfclk> = None;
    loop {
        let want = WANTED.load(Ordering::Acquire) != 0;
        if want && guard.is_none() {
            match super::mpsl::request_hfxo(mpsl).await {
                Ok(g) => {
                    guard = Some(g);
                    RUNNING.store(true, Ordering::Release);
                }
                Err(e) => {
                    warn!("HFXO request failed: {e:?}");
                    // Look again shortly instead of waiting for a change.
                    Timer::after_millis(200).await;
                    continue;
                }
            }
        } else if !want && guard.is_some() {
            RUNNING.store(false, Ordering::Release);
            guard = None;
        }
        CHANGED.wait().await;
    }
}
