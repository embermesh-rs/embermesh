//! What opening an app from the card needs besides hardware and a UI, so that the firmware, the
//! simulator and the tests follow the same rules.
//!
//! - [`cfg`](mod@cfg): an app's id, its permissions and its `APP.CFG`.
//! - [`package`]: the files of an app, read once, and their hash.
//! - [`approval`]: which apps the user has allowed, as records for the internal flash.
//! - [`shelf`]: the way from "open this" to a running app.
//! - [`kv`]: the table behind an app's `store`.
//! - [`value`], [`call`]: how a call of a running app is encoded, its number, the permission it
//!   needs and its status.
//! - [`send_gate`]: how often an app may ask to send.
//!
//! Everything that comes from the card or from an app is untrusted: a function that takes it returns
//! an error or `None` for bad input and never panics.

#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;
#[cfg(test)]
extern crate std;

pub mod approval;
pub mod call;
pub mod cfg;
pub mod kv;
pub mod package;
pub mod send_gate;
pub mod shelf;
#[cfg(test)]
mod test_rng;
pub mod value;
