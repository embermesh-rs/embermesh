//! seeed_sensecap_solar, wipe tool image: erases identity, contacts and bonds on the Seeed SenseCAP Solar Node P1 (with the external flash), then resets into the UF2 bootloader.
//! A tool image, never a node: it runs no role and has no radio, BLE, USB or logging. See `fw_nrf::wipe`.
#![no_std]
#![no_main]

use fw_nrf::boards::seeed_sensecap_solar::SeeedSensecapSolar;

#[cortex_m_rt::entry]
fn main() -> ! {
    fw_nrf::wipe::run::<SeeedSensecapSolar>()
}
