//! rak3401_1w, wipe tool image: erases identity, contacts and bonds on the RAK3401 1 W (no external flash), then resets into the UF2 bootloader.
//! A tool image, never a node: it runs no role and has no radio, BLE, USB or logging. See `fw_nrf::wipe`.
#![no_std]
#![no_main]

use fw_nrf::boards::rak3401_1w::Rak3401OneWatt;

#[cortex_m_rt::entry]
fn main() -> ! {
    fw_nrf::wipe::run::<Rak3401OneWatt>()
}
