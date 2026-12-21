//! seeed_wio_tracker_l1, maint tool image: serves the backup and restore protocol over USB for the Seeed Wio Tracker L1 (with the external flash).
//! A tool image, never a node: it runs no role and has no radio. See `fw_nrf::maint`.
#![no_std]
#![no_main]

use fw_nrf::boards::seeed_wio_tracker_l1::SeeedWioTrackerL1;

#[cortex_m_rt::entry]
fn main() -> ! {
    fw_nrf::maint::run::<SeeedWioTrackerL1>()
}
