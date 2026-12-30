//! The hibernation of the server roles' low-battery mode (ZephCore `low_battery_boot`): a node
//! whose battery is low sleeps, before its radio and its WiFi start, until the battery has
//! recovered.
//!
//! It is a deep sleep whose timer is always armed ([`boot::deep_sleep_for`]). Every wake is a
//! whole boot, which comes by here again. Nothing is written to the flash for it: that the node
//! was hibernating is kept in the retained block (`chip::retained`), and a node that loses the mark
//! goes by the lower sleep limit, so it starts sooner.

use embassy_sync::blocking_mutex::CriticalSectionMutex;
use embassy_time::Timer;
use embermesh::ext::low_batt::{HIBERNATE_CHECK_SECS, per_cell};
use embermesh::prefs::NodePrefs;
use esp_hal::gpio::Level;
use log::warn;

use crate::board::{BoardSpec, Parked, WiredKind};
use crate::chip::battery::Reader;
use crate::chip::{boot, retained, wired};
use crate::pure::hibernate::{Facts, host_seen};

/// How long to look for a USB host before the node goes to sleep, in steps of [`HOST_STEP_MS`]:
/// after a wake a host needs a moment to find the device again.
const HOST_STEPS: u32 = 50;
/// Milliseconds between two looks at the start-of-frame counter.
const HOST_STEP_MS: u64 = 20;

/// The boot check of a server role: returns if the node may start, else goes to deep sleep for
/// ten minutes. Call it after the prefs are loaded and before the radio executor and the WiFi
/// start, with `reader` the battery divider's (`None` on a board without one) and `cells` the
/// cells of the battery in series.
pub async fn boot_check(
    spec: &'static BoardSpec,
    prefs: &NodePrefs,
    facts: Facts,
    cells: u8,
    reader: Option<&mut Reader>,
    parked: &mut Parked,
    off_pin: Option<(u8, Level)>,
) {
    if !facts.asks_battery() {
        return;
    }
    let lim = prefs.lowbatt_limits();
    let mv = per_cell(battery_mv(reader).await.unwrap_or(0), cells);
    if !facts.sleep(mv, false, &lim) || !facts.sleep(mv, usb_host(spec).await, &lim) {
        return;
    }
    warn!("battery {mv} mV: hibernating until {} mV", lim.resume);
    // Let the line out before the USB goes away.
    Timer::after_millis(20).await;
    retained::set_hibernating();
    // One critical section from the first hold to the sleep, as in the power-off.
    CriticalSectionMutex::new(()).lock(|_| {
        crate::hold_for_sleep(spec, parked, off_pin);
        boot::deep_sleep_for(HIBERNATE_CHECK_SECS, spec.wake_button)
    })
}

/// One reading of the battery, by the divider or the power chip; `None` without one.
async fn battery_mv(reader: Option<&mut Reader>) -> Option<u16> {
    #[cfg(feature = "axp2101")]
    if let Some(mv) = crate::chip::pmu::read_now() {
        return Some(mv);
    }
    match reader {
        Some(r) => r.read_now().await,
        None => None,
    }
}

/// Whether a USB host shows up on the bus within a second. False on a board whose USB connector
/// goes to a USB-to-UART bridge, which does not show one.
async fn usb_host(spec: &BoardSpec) -> bool {
    if spec.wired != WiredKind::UsbJtag {
        return false;
    }
    let first = wired::sof_frame();
    for _ in 0..HOST_STEPS {
        Timer::after_millis(HOST_STEP_MS).await;
        if host_seen(first, wired::sof_frame()) {
            return true;
        }
    }
    false
}
