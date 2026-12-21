//! seeed_wio_tracker_l1, wipe tool image: erases identity, contacts and bonds on the Seeed Wio Tracker L1 (with the external flash), then resets into the UF2 bootloader.
//! A tool image, never a node: it runs no role and has no radio, BLE, USB or logging. See `fw_nrf::wipe`.
#![no_std]
#![no_main]

use fw_nrf::boards::seeed_wio_tracker_l1::SeeedWioTrackerL1;

#[cortex_m_rt::entry]
fn main() -> ! {
    fw_nrf::wipe::run::<SeeedWioTrackerL1>()
}
