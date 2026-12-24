//! EmberMesh's backup format, shared by `cargo xtask` and the web flasher (through WASM).
//!
//! `no_std` plus `alloc`, no dependencies besides `em-maint` and `zeroize`, no I/O, no `unsafe`. Everything here parses untrusted
//! input (a tar, an envelope header, `INFO_UF2.TXT`, `CURRENT.UF2`), so every length is bounded
//! and every arithmetic step is checked; nothing panics on bad input. Encryption is not here:
//! only the envelope header is.
//!
//! - [`layout`]: what each board keeps in flash and which files a backup of it holds.
//! - [`manifest`]: the `.crc` text and `board.txt`.
//! - [`uf2`]: UF2 files of the nRF52840 bootloader.
//! - [`drive`]: `INFO_UF2.TXT`, `CURRENT.UF2` to `app.bin`, and what an app is.
//! - [`maint`]: the INFO reply of the maint tool image, checked against a board's layout.
//! - [`otafix`]: whether an OTAFIX bootloader update may go ahead, and whether it took.
//! - [`gdfu`]: the same for the GDFU bootloader, which updates over the LoRa radio.
//! - [`tar`] and [`archive`]: the ustar container and the backup inside it.
//! - [`envelope`]: the 48-byte header of an encrypted backup file.

#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;
#[cfg(test)]
extern crate std;

pub mod archive;
pub mod drive;
pub mod envelope;
mod error;
pub mod gdfu;
pub mod layout;
pub mod maint;
pub mod manifest;
pub mod otafix;
pub mod sha256;
pub mod tar;
pub mod uf2;

pub use error::{Error, ErrorKind, Result};
