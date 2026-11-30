//! Compiles `fw-esp/src/pure` for the host so its unit tests run:
//!
//! ```text
//! cargo test --manifest-path fw-esp/host-tests/Cargo.toml --target x86_64-unknown-linux-gnu
//! ```
//!
//! (`--target` is needed because `fw-esp/.cargo/config.toml` defaults to the chip.)

#![no_std]

#[cfg(test)]
extern crate std;

#[path = "../../src/pure/mod.rs"]
#[allow(missing_docs)]
pub mod pure;

#[cfg(test)]
mod partitions;

/// The hardware-free parts of the chip modules (their hardware parts are behind
/// `cfg(target_os = "none")`), for their unit tests.
#[cfg(test)]
#[path = "../../src/chip"]
mod chip {
    pub mod retained;
    pub mod rng;
    pub mod temp;
    pub mod wired;
}
