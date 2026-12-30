//! The firmware roles.

pub mod companion;
pub mod kiss;
pub mod observer;
pub(crate) mod radio_glue;
pub mod repeater;
pub mod room;
pub mod sensor;
pub(crate) mod server;

#[cfg(test)]
mod guard_tests;
#[cfg(test)]
mod low_batt_tests;
#[cfg(test)]
mod uplink_tests;
