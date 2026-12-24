//! Compiles `fw-nrf/src/pure` for the host so its unit tests run:
//!
//! ```text
//! cargo test --manifest-path fw-nrf/host-tests/Cargo.toml --target x86_64-unknown-linux-gnu
//! ```
//!
//! (`--target` is needed because `fw-nrf/.cargo/config.toml` defaults to the chip.)

#![no_std]

#[cfg(test)]
extern crate std;

#[path = "../../src/pure/mod.rs"]
#[allow(missing_docs)]
pub mod pure;

#[cfg(test)]
mod nrf54_conformance;
#[cfg(test)]
mod off_pins;
