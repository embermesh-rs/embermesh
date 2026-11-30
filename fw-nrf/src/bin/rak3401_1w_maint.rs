//! rak3401_1w, maint tool image: serves the backup and restore protocol over USB for the RAK3401 1 W (no external flash).
//! A tool image, never a node: it runs no role and has no radio, BLE or logging. See `fw_nrf::maint`.
#![no_std]
#![no_main]

use fw_nrf::boards::rak3401_1w::Rak3401OneWatt;

#[cortex_m_rt::entry]
fn main() -> ! {
    fw_nrf::maint::run::<Rak3401OneWatt>()
}
