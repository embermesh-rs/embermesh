//! The firmware's pure logic: no hardware, no `unsafe`, nothing outside `core`, `heapless` and
//! `em-app`'s plain types. The firmware crate itself only builds for the chip, so these modules
//! are also compiled into the host test crate (`fw-nrf/host-tests`) with `#[path]`, which runs
//! their unit tests. Do not `use crate::...` outside this directory from here.

pub mod battery;
pub mod blink;
pub mod bond_erase;
pub mod cli_caps;
pub mod epd_power;
pub mod epd_sched;
pub mod erase;
pub mod fault_guard;
pub mod find_silence;
pub mod font5x7;
pub mod health;
pub mod hibernate;
pub mod lfclk;
pub mod light;
pub mod logo;
#[rustfmt::skip]
pub mod logo_art;
pub mod maint;
pub mod melody;
pub mod mono;
pub mod panic_mark;
pub mod power_stats;
pub mod radio_limits;
pub mod redraw;
pub mod reset;
pub mod splash;
pub mod taps;
pub mod test_cmd;
pub mod theme;
pub mod uart_baud;
pub mod ui;
pub mod uicr;
pub mod usb_power;
pub mod window;
pub mod wipe;
pub mod xtal;
