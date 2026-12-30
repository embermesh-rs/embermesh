//! The hibernation of the server roles' low-battery mode (ZephCore `low_battery_boot`): a node
//! whose battery is low waits here, in the boot, before its radio starts, until the battery has
//! recovered.
//!
//! The chip idles in System ON, not System OFF: the timer that ends the wait keeps running, and
//! the watchdog restarts a node that hangs in it. Every way out is a restart, and that boot
//! reads the battery again, unless the reset button caused it.

use embassy_nrf::Peri;
use embassy_nrf::gpio::Level;
use embassy_time::Timer;
use embermesh::datastore::{SHUTDOWN_LOW_VOLTAGE, save_shutdown_reason};
use embermesh::ext::low_batt::per_cell;
use embermesh::prefs::NodePrefs;
use embermesh::storage::Storage;
use log::warn;

use crate::board::{self, BoardSpec};
use crate::chip::saadc::BatterySampler;
use crate::chip::{self, WdtPeri, retained, soc, wdt};
use crate::pure::hibernate::{STEP_SECS, Step, Wait, stay_down};

/// What this boot found.
#[derive(Clone, Copy, Debug)]
pub struct Boot {
    /// The battery as read at this boot, 0 for no reading.
    pub battery_mv: u16,
    /// Cells of the battery in series.
    pub cells: u8,
    /// The last run left the mark of a hibernation, in the flash or in the retained RAM.
    pub was_hibernating: bool,
    /// A press of the reset button started this boot. It starts the node once; while it runs, the
    /// role checks the battery as usual.
    pub pin_reset: bool,
}

/// The boot check of a server role: returns if the node may start, else waits and restarts it.
/// Call it after the prefs are loaded and before the radio executor starts.
pub async fn boot_check<S: Storage>(
    spec: &'static BoardSpec,
    prefs: &NodePrefs,
    boot: Boot,
    sampler: &mut Option<BatterySampler>,
    wdt_p: &Peri<'static, WdtPeri>,
    store: &mut S,
) {
    let external = || soc::external_power() == Some(true);
    if prefs.lowbatt_on == 0 || external() {
        return;
    }
    // Without a sampler nothing could end the wait.
    let Some(sampler) = sampler.as_mut() else {
        return;
    };
    let lim = prefs.lowbatt_limits();
    let mv = per_cell(boot.battery_mv, boot.cells);
    if !stay_down(mv, &lim, boot.was_hibernating, boot.pin_reset) {
        return;
    }
    warn!("battery {mv} mV: hibernating until {} mV", lim.resume);
    // The boot went well this far: waiting here is no unclean boot. From here on only the watchdog
    // would notice a hang; this loop reloads it only between its steps.
    chip::boot::mark_healthy();
    // The next boot goes by the resume limit again, and says why the node was down. The mark in the
    // retained RAM does for a restart by the watchdog and for the one below, the mark in the flash
    // for a panic, whose own marker replaces the RAM's, and for a power loss. Each boot removes the
    // one in the flash, so it is written once per restart.
    retained::store_hibernating();
    wdt::start_ahead(wdt_p);
    let saved = save_mark(store).await;
    board::park_raw(spec.lora_nreset.0, spec.lora_nreset.1, Level::Low);
    for &(port, pin, level) in spec.off_pins {
        if !spec.hibernate_keep.contains(&(port, pin)) {
            board::park_raw(port, pin, level);
        }
    }

    let mut wait = Wait::new();
    loop {
        Timer::after_secs(u64::from(STEP_SECS)).await;
        wdt::kick();
        match wait.step(external()) {
            Step::Wait => {}
            Step::Restart => break,
            Step::Read => {
                // For a restart by the watchdog, which stores no time of its own.
                retained::store_estimate();
                let mv = per_cell(sampler.sample_mv().await.unwrap_or(0), boot.cells);
                if wait.over(mv, &lim) {
                    break;
                }
            }
        }
    }
    if !saved {
        save_mark(store).await;
    }
    chip::boot::reboot_to_hibernate()
}

/// Writes the mark of a hibernation to the flash; false if that failed.
async fn save_mark<S: Storage>(store: &mut S) -> bool {
    save_shutdown_reason(store, SHUTDOWN_LOW_VOLTAGE)
        .await
        .inspect_err(|e| warn!("low-battery mark not saved: {e}"))
        .is_ok()
}
