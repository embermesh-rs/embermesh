//! ZephCore radio drivers and the radio service.
//!
//! - [`LoRaChip`]: the async chip interface, driven by the
//!   radio service on the radio `InterruptExecutor`.
//! - [`sx126x::Sx126x`]: SX1261/SX1262/SX1268 driver on `embedded-hal-async`
//!   (`SpiDevice`, `Wait` inputs for DIO1 and BUSY, `OutputPin` reset).
//! - [`radio_split`]: turns a chip into a [`RadioService`] (the radio task)
//!   and a [`RadioPort`] (`meshcore::radio::Radio` for the mesh task), which
//!   talk only through a `static` [`RadioShared`]. [`RadioControl`] carries
//!   the settings the CLI and roles change.
//! - [`timing`]: time on air and the bounds derived from it.
//! - [`busy::RxBusyGate`]: the HEADER_VALID / PREAMBLE_DETECTED RX-busy gate
//!   (ZephCore ADR 0006).
//! - [`cad`]: the adaptive CAD controller and its status line.
//! - [`lbt`]: listen-before-talk counters and their status text.
//! - [`noise_floor`]: the noise-floor estimator.

#![no_std]
#![forbid(unsafe_code)]

pub mod busy;
pub mod cad;
mod chip;
#[cfg(feature = "dmg-test")]
mod dmg_test;
pub mod lbt;
pub mod lr1110;
pub mod lr2021;
pub mod noise_floor;
pub mod port;
pub mod service;
pub mod sx126x;
#[cfg(test)]
mod test_log;
pub mod timing;
mod types;

pub use busy::{GateVerdict, RxBusyGate};
pub use chip::LoRaChip;
pub use lbt::{LbtCounters, format_lbt_counters};
pub use port::{
    CadStatus, DamagedSlot, DcFallback, RadioBufs, RadioControl, RadioEvent, RadioFault, RadioPort,
    RadioShared, RadioWake,
};
pub use service::{RadioService, radio_split};
pub use timing::time_on_air_ms;
pub use types::{
    CadParams, CadProbe, CadTx, ChipCaps, ChipHealth, ChipInfo, DcWindow, Irq, LoraChipKind,
    LoraHwCaps, ModemConfig, PaMode, RxMeta, RxRead, Tcxo,
};

/// This image never transmits (feature `tx-lock`): the port refuses every frame, as with a closed gate,
/// while the node itself takes its gate for open. So a bench can go through everything up to the radio.
pub const TX_LOCKED: bool = cfg!(feature = "tx-lock");
