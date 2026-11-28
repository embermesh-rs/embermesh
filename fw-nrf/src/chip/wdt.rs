//! The hardware watchdog (30 s; D78) with a heartbeat gate.
//!
//! The mesh loop bumps [`HEARTBEAT`] on every iteration (it wakes at least every 10 s), and the
//! board task feeds the watchdog only if the heartbeat moved since the last feed, so a wedged
//! mesh task or executor is reset instead of feeding a dead loop. The WDT runs during sleep and
//! pauses while a debugger halts the core. A WDT that is already running (it survives a soft
//! reset) is reused.
//!
//! D78: if HIL-1(e) shows the UF2 bootloader does not survive a running WDT, set [`WATCHDOG`] to
//! `None`.

use core::sync::atomic::{AtomicU32, Ordering};

use embassy_nrf::Peri;
use embassy_nrf::wdt::{Config, HaltConfig, SleepConfig, Watchdog, WatchdogHandle};
use log::{info, warn};

use super::{WDT_REGS, WdtPeri};

/// Watchdog timeout in seconds.
pub const TIMEOUT_SECS: u32 = 30;

/// The configured watchdog timeout, or `None` for no watchdog (D78).
pub const WATCHDOG: Option<u32> = Some(TIMEOUT_SECS);

/// Bumped by the mesh loop on every iteration.
static HEARTBEAT: AtomicU32 = AtomicU32::new(0);

/// Records that the mesh loop is alive.
pub fn beat() {
    HEARTBEAT.fetch_add(1, Ordering::Relaxed);
}

/// The current heartbeat count (moves while the mesh loop runs).
pub fn heartbeat() -> u32 {
    HEARTBEAT.load(Ordering::Relaxed)
}

/// Reloads every enabled watchdog reload-request channel (`RREN`), not only channel 0: an
/// adopted watchdog (it survives a soft reset) may have been started with more channels, and the
/// watchdog only reloads when all enabled ones were requested. For blocking operations that
/// outlast the board task's feed period (flash erase and format loops), which call it between
/// steps; it is not gated on the heartbeat, so only code that is known to make progress may call
/// it. Harmless when the watchdog is not running.
pub fn kick() {
    let wdt = WDT_REGS;
    let enabled = wdt.rren().read();
    for n in 0..8 {
        if enabled.rr(n) {
            wdt.rr(n)
                .write(|w| w.set_rr(embassy_nrf::pac::wdt::vals::Rr::Reload));
        }
    }
}

/// A running watchdog and the heartbeat seen at the last feed.
pub struct Dog {
    /// Kept so the channel stays registered with the HAL; feeding goes through [`kick`], which also
    /// reloads the other channels of an adopted watchdog.
    _handle: WatchdogHandle,
    _wdt: Watchdog,
    seen: u32,
}

impl core::fmt::Debug for Dog {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Dog")
            .field("seen", &self.seen)
            .finish_non_exhaustive()
    }
}

/// Starts the watchdog (or adopts the one that is running). `None` if disabled by [`WATCHDOG`]
/// or if a running watchdog cannot be adopted.
pub fn start(wdt: Peri<'static, WdtPeri>) -> Option<Dog> {
    let secs = WATCHDOG?;
    let mut want = Config::default();
    want.timeout_ticks = secs * 32_768;
    want.action_during_sleep = SleepConfig::Run;
    want.action_during_debug_halt = HaltConfig::Pause;
    let (wdt, handle) = match Watchdog::try_new::<_, 1>(wdt, want) {
        Ok((w, [h])) => (w, h),
        Err(wdt) => {
            // Running with another configuration (it cannot be changed until a power-on or
            // watchdog reset): feed it as it is.
            let Some(cur) = Config::try_new(&wdt) else {
                warn!("watchdog: running but its configuration cannot be read; not feeding it");
                return None;
            };
            warn!(
                "watchdog: already running with {} s timeout; adopting it",
                cur.timeout_ticks / 32_768
            );
            match Watchdog::try_new::<_, 1>(wdt, cur) {
                Ok((w, [h])) => (w, h),
                Err(_) => {
                    warn!("watchdog: cannot adopt the running watchdog; not feeding it");
                    return None;
                }
            }
        }
    };
    info!("watchdog: {secs} s, fed while the mesh loop beats");
    Some(Dog {
        _handle: handle,
        _wdt: wdt,
        seen: HEARTBEAT.load(Ordering::Relaxed),
    })
}

impl Dog {
    /// Feeds the watchdog unconditionally (the fault console, where there is no mesh loop).
    pub fn feed(&mut self) {
        kick();
    }

    /// Feeds the watchdog if the mesh loop beat since the last feed. Returns whether it fed.
    pub fn feed_if_alive(&mut self) -> bool {
        let now = HEARTBEAT.load(Ordering::Relaxed);
        if now == self.seen {
            return false;
        }
        self.seen = now;
        kick();
        true
    }
}
