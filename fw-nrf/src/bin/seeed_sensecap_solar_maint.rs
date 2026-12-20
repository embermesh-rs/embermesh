//! seeed_sensecap_solar, maint tool image: serves the backup and restore protocol over USB for the Seeed SenseCAP Solar Node P1 (with the external flash).
//! A tool image, never a node: it runs no role and has no radio, BLE or logging. See `fw_nrf::maint`.
#![no_std]
#![no_main]

use fw_nrf::boards::seeed_sensecap_solar::SeeedSensecapSolar;

#[cortex_m_rt::entry]
fn main() -> ! {
    fw_nrf::maint::run::<SeeedSensecapSolar>()
}
