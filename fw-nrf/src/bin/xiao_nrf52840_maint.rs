//! xiao_nrf52840, maint tool image: serves the backup and restore protocol over USB for the XIAO nRF52840 (with the external flash).
//! A tool image, never a node: it runs no role and has no radio, BLE or logging. See `fw_nrf::maint`.
#![no_std]
#![no_main]

use fw_nrf::boards::xiao_nrf52840::XiaoNrf52840;

#[cortex_m_rt::entry]
fn main() -> ! {
    fw_nrf::maint::run::<XiaoNrf52840>()
}
