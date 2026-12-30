//! The firmware's pure logic: no hardware, no `unsafe`, nothing outside `core`, `heapless` and the
//! plain types of the crates it serves (`embermesh`, `em-app`, `em-ui`, `em-lua`, `em-appkit`). The firmware crate itself only builds for the chip, so these modules
//! are also compiled into the host test crate (`fw-esp/host-tests`) with `#[path]`, which runs
//! their unit tests. Do not `use crate::...` outside this directory from here.
//!
//! The chip-neutral modules are shared with the nRF firmware, included from `fw-nrf/src/pure` by
//! path, so both firmwares keep one copy of them.

// Apps against the WiFi (`lua-apps`), only in that build and the host tests (as `sd_policy` below).
#[cfg(any(feature = "lua-apps", not(target_os = "none")))]
pub mod app_back;
#[cfg(any(feature = "lua-apps", not(target_os = "none")))]
pub mod app_call;
#[cfg(any(feature = "lua-apps", not(target_os = "none")))]
pub mod app_events;
#[cfg(any(feature = "lua-apps", not(target_os = "none")))]
pub mod app_gate;
#[cfg(any(feature = "lua-apps", not(target_os = "none")))]
pub mod app_jobs;
#[cfg(any(feature = "lua-apps", not(target_os = "none")))]
pub mod app_limit;
#[cfg(any(feature = "lua-apps", not(target_os = "none")))]
pub mod app_run;
#[cfg(any(feature = "lua-apps", not(target_os = "none")))]
pub mod app_shelf;
#[cfg(any(feature = "lua-apps", not(target_os = "none")))]
pub mod app_tone;
#[cfg(any(feature = "lua-apps", not(target_os = "none")))]
pub mod app_view;
#[cfg(any(feature = "lua-apps", not(target_os = "none")))]
pub mod app_volume;
// The T-Beam Supreme's power chip, only in its build (feature `axp2101`) and the host tests.
#[cfg(any(feature = "axp2101", not(target_os = "none")))]
pub mod axp2101;
pub mod battery_adc;
#[path = "../../../fw-nrf/src/pure/blink.rs"]
pub mod blink;
pub mod board_hw;
#[path = "../../../fw-nrf/src/pure/bond_erase.rs"]
pub mod bond_erase;
pub mod build_num;
// The keys that close an app, as `app_call`.
#[cfg(any(feature = "lua-apps", not(target_os = "none")))]
pub mod close_keys;
pub mod dhcp;
pub mod esp_reset;
pub mod fan;
// The T-Deck GPS probe, only in the T-Deck build and the host tests (as `sd_policy` below).
#[cfg(any(feature = "tdeck-ui", not(target_os = "none")))]
pub mod gps_probe;
// The handheld's OTA logic, only in the T-Deck's `handheld-ota` build and the host tests (as
// `sd_policy` below).
#[cfg(any(feature = "handheld-ota", not(target_os = "none")))]
pub mod handheld_ota;
#[path = "../../../fw-nrf/src/pure/health.rs"]
pub mod health;
pub mod hibernate;
pub mod http;
pub mod memmap;
pub mod net_limits;
pub mod ota_path;
#[path = "../../../fw-nrf/src/pure/panic_mark.rs"]
pub mod panic_mark;
pub mod partition;
// The order of the T-Deck's small files, only in its `handheld-ota` build and the host tests.
#[cfg(any(feature = "handheld-ota", not(target_os = "none")))]
pub mod platform_file;
pub mod power;
#[path = "../../../fw-nrf/src/pure/reset.rs"]
pub mod reset;
// The T-Deck card store's policy, only in the T-Deck build and the host tests: compiled into the
// other images, even unused, it changed their code (they stay byte-identical without it).
#[cfg(any(feature = "tdeck-ui", not(target_os = "none")))]
pub mod sd_policy;
pub mod sntp_retry;
// The bus of `axp2101`, with it.
#[cfg(any(feature = "axp2101", not(target_os = "none")))]
pub mod soft_i2c;
// The order of the T-Deck's strips, like `sd_policy`.
#[cfg(any(feature = "tdeck-ui", not(target_os = "none")))]
pub mod strip_order;
// The T-Deck's System info (image length, stack high-water mark), only in the T-Deck build and
// the host tests, like `sd_policy`.
#[cfg(any(feature = "tdeck-ui", not(target_os = "none")))]
pub mod sysinfo;
// The T-Deck's power savings (input polling, GPS standby, CPU clock), like `sd_policy`.
#[cfg(any(feature = "tdeck-ui", not(target_os = "none")))]
pub mod tdeck_power;
pub mod touch;
