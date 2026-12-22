//! rak_wismesh_tag, maint tool image: serves the backup and restore protocol over USB for the RAK WisMesh Tag (no external flash).
//! A tool image, never a node: it runs no role and has no radio. See `fw_nrf::maint`.
#![no_std]
#![no_main]

use fw_nrf::boards::rak_wismesh_tag::RakWismeshTag;

#[cortex_m_rt::entry]
fn main() -> ! {
    fw_nrf::maint::run::<RakWismeshTag>()
}
