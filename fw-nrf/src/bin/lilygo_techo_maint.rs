//! lilygo_techo, maint tool image: serves the backup and restore protocol over USB for the LilyGo T-Echo (with the external flash).
//! A tool image, never a node: it runs no role and has no radio, BLE or logging. See `fw_nrf::maint`.
#![no_std]
#![no_main]

use fw_nrf::boards::lilygo_techo::LilygoTecho;

#[cortex_m_rt::entry]
fn main() -> ! {
    fw_nrf::maint::run::<LilygoTecho>()
}
