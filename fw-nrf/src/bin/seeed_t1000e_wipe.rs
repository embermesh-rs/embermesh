//! seeed_t1000e, wipe tool image: erases identity, contacts and bonds on the Seeed T1000-E (no external flash used), then resets into the UF2 bootloader.
//! A tool image, never a node: it runs no role and has no radio, BLE, USB or logging. See `fw_nrf::wipe`.
#![no_std]
#![no_main]

use fw_nrf::boards::seeed_t1000e::SeeedT1000e;

#[cortex_m_rt::entry]
fn main() -> ! {
    fw_nrf::wipe::run::<SeeedT1000e>()
}
