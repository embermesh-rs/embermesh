//! The firmware's pure logic: no hardware, no `unsafe`, nothing outside `core`, `heapless` and
//! `em-app`'s plain types. The firmware crate itself only builds for the chip, so these modules
//! are also compiled into the host test crate (`fw-esp/host-tests`) with `#[path]`, which runs
//! their unit tests. Do not `use crate::...` outside this directory from here.
//!
//! The chip-neutral modules are shared with the nRF firmware, included from `fw-nrf/src/pure` by
//! path, so both firmwares keep one copy of them.

#[path = "../../../fw-nrf/src/pure/blink.rs"]
pub mod blink;
#[path = "../../../fw-nrf/src/pure/bond_erase.rs"]
pub mod bond_erase;
pub mod build_num;
pub mod dhcp;
pub mod esp_reset;
#[path = "../../../fw-nrf/src/pure/health.rs"]
pub mod health;
pub mod http;
pub mod memmap;
pub mod net_limits;
pub mod ota_path;
#[path = "../../../fw-nrf/src/pure/panic_mark.rs"]
pub mod panic_mark;
pub mod partition;
#[path = "../../../fw-nrf/src/pure/reset.rs"]
pub mod reset;
pub mod sntp_retry;
pub mod touch;
