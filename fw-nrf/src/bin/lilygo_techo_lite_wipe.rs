//! lilygo_techo_lite, wipe tool image: erases identity, contacts and bonds on the LilyGo T-Echo Lite, then resets into the UF2 bootloader.
//! A tool image, never a node: it runs no role and has no radio, BLE, USB or logging. See `fw_nrf::wipe`.
#![no_std]
#![no_main]

use fw_nrf::boards::lilygo_techo_lite::LilygoTechoLite;

#[cortex_m_rt::entry]
fn main() -> ! {
    fw_nrf::wipe::run::<LilygoTechoLite>()
}
