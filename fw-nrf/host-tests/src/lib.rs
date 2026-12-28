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

// The host-testable part of the vendored nRF54L buffered UART driver, and the model that runs it.
#[cfg(test)]
#[path = "../../../vendor/embassy-nrf/src/buffered_uarte/rx_watch.rs"]
mod rx_watch;

#[cfg(test)]
mod buffered_uarte_rx;

#[cfg(test)]
mod nrf54_conformance;
#[cfg(test)]
mod off_pins;
