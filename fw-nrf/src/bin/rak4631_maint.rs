//! rak4631, maint tool image: serves the backup and restore protocol over USB for the RAK4631 (no external flash used).
//! A tool image, never a node: it runs no role and has no radio, BLE or logging. See `fw_nrf::maint`.
#![no_std]
#![no_main]

use fw_nrf::boards::rak4631::Rak4631;

#[cortex_m_rt::entry]
fn main() -> ! {
    fw_nrf::maint::run::<Rak4631>()
}
