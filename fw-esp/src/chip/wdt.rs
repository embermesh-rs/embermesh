//! The TIMG1 main watchdog (30 s) with a heartbeat gate, the same contract as on nRF.
//!
//! The mesh loop bumps the heartbeat on every iteration ([`beat`], it wakes at least every 10 s),
//! and the board task feeds the watchdog only if the heartbeat moved since the last feed, so a
//! wedged mesh task or executor is reset instead of feeding a dead loop. Stage 0 resets the whole
//! system (CPU, peripherals and the RTC domain's digital part, not the RTC memory), so the next
//! boot reads a main watchdog reset (`WATCHDOG`) and counts it as unclean. `esp_hal::init` turns
//! the watchdogs left by the bootloader off, so [`start`] always configures a stopped timer group
//! (on nRF a running watchdog may have to be adopted).

use core::sync::atomic::{AtomicU32, Ordering};

use esp_hal::peripherals::TIMG1;
use esp_hal::time::Duration;
use esp_hal::timer::timg::{MwdtStage, MwdtStageAction, TimerGroup, Wdt};
use log::info;

/// Watchdog timeout in seconds.
pub const TIMEOUT_SECS: u32 = 30;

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

/// A running watchdog and the heartbeat seen at the last feed.
pub struct Dog {
    wdt: Wdt<TIMG1<'static>>,
    seen: u32,
}

impl core::fmt::Debug for Dog {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Dog")
            .field("seen", &self.seen)
            .finish_non_exhaustive()
    }
}

/// Starts the watchdog: stage 0 resets the whole system after [`TIMEOUT_SECS`].
pub fn start(timg1: TIMG1<'static>) -> Option<Dog> {
    let mut wdt = TimerGroup::new(timg1).wdt;
    wdt.set_timeout(
        MwdtStage::Stage0,
        Duration::from_secs(u64::from(TIMEOUT_SECS)),
    );
    wdt.set_stage_action(MwdtStage::Stage0, MwdtStageAction::ResetSystem);
    wdt.enable();
    wdt.feed();
    info!("watchdog: {TIMEOUT_SECS} s, fed while the mesh loop beats");
    Some(Dog {
        wdt,
        seen: heartbeat(),
    })
}

impl Dog {
    /// Feeds the watchdog unconditionally (the fault console, where there is no mesh loop).
    pub fn feed(&mut self) {
        self.wdt.feed();
    }

    /// Feeds the watchdog if the mesh loop beat since the last feed. Returns whether it fed.
    pub fn feed_if_alive(&mut self) -> bool {
        let now = heartbeat();
        if now == self.seen {
            return false;
        }
        self.seen = now;
        self.wdt.feed();
        true
    }
}
