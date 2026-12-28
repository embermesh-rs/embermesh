//! The nRF52840 flash and RAM layout shared by the chip layer (the Adafruit UF2 bootloader with a
//! resident SoftDevice).
//!
//! The application starts right after the SoftDevice (0x26000 or 0x27000: per board, set by
//! `build.rs`, so there is no `APP_START` here) and ends at [`APP_END`], where the bond store
//! begins; `/lfs` follows it and the bootloader starts at 0xF4000. `memory_x.rs` keeps its own
//! copy of these numbers (a build script cannot import the crate) and `build.rs` exports them as
//! `EM_NRF52_*`; the assertions below fail the build if the two ever differ.

use crate::parse_u32;

/// End of the application (exclusive); the bond store starts here.
pub const APP_END: u32 = 0x000D_0000;
/// Start of the bond store (A/B slots at +0 and +0x1000).
pub const BOND_START: u32 = 0x000D_0000;
/// Length of the bond store.
pub const BOND_LEN: u32 = 0x4000;
/// Start of the internal `/lfs` volume.
pub const LFS_START: u32 = 0x000D_4000;
/// Length of the internal `/lfs` volume (32 blocks of 4096 bytes).
pub const LFS_LEN: u32 = 0x0002_0000;
/// Flash page (erase) size.
pub const PAGE: u32 = crate::pure::window::PAGE;
/// Program granularity of the flash.
pub const PROG: u32 = 4;
/// First byte of RAM the application may use (the MBR keeps 8 bytes).
pub const RAM_START: u32 = 0x2000_0008;
/// End of RAM (exclusive).
pub const RAM_END: u32 = 0x2004_0000;
/// Lowest address that survives a soft reset (the bootloader wipes RAM below it).
pub const RETAINED_MIN: u32 = 0x2000_D000;

const _: () = assert!(APP_END == BOND_START && BOND_START + BOND_LEN == LFS_START);
const _: () = assert!(
    LFS_START + LFS_LEN == 0x000F_4000,
    "/lfs ends where the bootloader starts"
);
// The build script's copy.
const _: () = assert!(parse_u32(env!("EM_NRF52_APP_END")) == APP_END);
const _: () = assert!(parse_u32(env!("EM_NRF52_BOND_START")) == BOND_START);
const _: () = assert!(parse_u32(env!("EM_NRF52_RAM_START")) == RAM_START);
const _: () = assert!(parse_u32(env!("EM_NRF52_RAM_END")) == RAM_END);
const _: () = assert!(parse_u32(env!("EM_NRF52_RETAINED_MIN")) == RETAINED_MIN);
