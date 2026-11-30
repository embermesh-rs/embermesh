//! heltec_t1, maint tool image: serves the backup and restore protocol over USB for the Heltec Mesh Node T1 (no external flash).
//! A tool image, never a node: it runs no role and has no radio, BLE or logging. See `fw_nrf::maint`.
#![no_std]
#![no_main]

use fw_nrf::boards::heltec_t1::HeltecT1;

#[cortex_m_rt::entry]
fn main() -> ! {
    fw_nrf::maint::run::<HeltecT1>()
}
