//! How long the main thread was busy (feature `lua-apps`), for the time limit of an app: the app
//! runs only while that thread is idle ([`crate::pure::app_limit`]).

use core::cell::RefCell;

use embassy_sync::blocking_mutex::Mutex;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_time::Instant;

use crate::pure::app_limit::Meter;

static METER: Mutex<CriticalSectionRawMutex, RefCell<Meter>> =
    Mutex::new(RefCell::new(Meter::new()));

/// Calls `f` with the count and the time now, microseconds. Any thread.
pub(super) fn with<R>(f: impl FnOnce(&Meter, u64) -> R) -> R {
    METER.lock(|m| f(&m.borrow(), Instant::now().as_micros()))
}

/// The longest the main thread was busy without a break since the last call, microseconds.
#[cfg(feature = "lua-bench")]
pub(super) fn take_longest() -> u64 {
    METER.lock(|m| m.borrow_mut().take_longest())
}

/// Counts for the main thread's executor.
#[derive(Debug)]
pub struct Hooks;

impl esp_rtos::embassy::Callbacks for Hooks {
    fn before_poll(&mut self) {
        METER.lock(|m| m.borrow_mut().begin(Instant::now().as_micros()));
    }

    fn on_idle(&mut self) {
        METER.lock(|m| m.borrow_mut().end(Instant::now().as_micros()));
    }
}
