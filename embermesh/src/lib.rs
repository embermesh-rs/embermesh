//! ZephCore roles, extensions, CLI and prefs schema.
//!
//! The roles, CLI and prefs are in the modules below.

#![no_std]
#![forbid(unsafe_code)]

#[cfg(test)]
extern crate std;
// The contact overflow of the on-device UI build keeps its records on the heap.
#[cfg(any(test, feature = "ui-tap"))]
extern crate alloc;

pub mod board;
pub mod bootloader;
pub mod bridge;
pub mod cli;
pub mod cli_console;
pub mod clock;
pub mod datastore;
pub mod effects;
pub mod environment;
pub mod ext;
pub mod extension;
pub mod gps;
pub mod link;
pub mod ota_image;
pub mod policy;
pub mod prefs;
pub mod radio_ctl;
pub mod role;
pub mod roles;
pub mod sign_guard;
pub mod storage;
#[cfg(any(test, feature = "testkit"))]
pub mod testkit;
pub mod tx_guard;
pub mod ui;
#[cfg(any(test, feature = "ui-tap"))]
pub mod ui_tap;
pub mod uplink;
pub mod version;
