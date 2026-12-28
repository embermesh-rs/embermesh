//! The nRF54L15 flash (RRAM) and RAM layout shared by the chip layer.
//!
//! There is no bootloader: the image links at RRAM 0x0 and is flashed over SWD only. The bond
//! store takes the top 16 KiB of ZephCore's (unused) slot0; ZephCore's `/lfs` (23 blocks of 4 KiB)
//! follows it unchanged, and 0x165000..0x17D000 (FLPR, reserved) and UICR are never written. RAM
//! is the full 256 KiB: the FLPR, whose RAM ZephCore reserves, is never started (embassy-nrf's
//! `FlprReset::Reset`), and the nRF54 spike found the top 68 KiB clean under a pattern test. `memory_x.rs`
//! keeps its own copy of these numbers and `build.rs` exports them as `EM_NRF54L_*`; the assertions below fail the
//! build if the two ever differ.

use crate::parse_u32;

/// Start of the application (the image links at RRAM 0x0).
pub const APP_START: u32 = 0x0000_0000;
/// End of the application (exclusive); the bond store starts here.
pub const APP_END: u32 = 0x0014_A000;
/// Start of the bond store (A/B slots at +0 and +0x1000).
pub const BOND_START: u32 = 0x0014_A000;
/// Length of the bond store.
pub const BOND_LEN: u32 = 0x4000;
/// Start of ZephCore's internal `/lfs` volume.
pub const LFS_START: u32 = 0x0014_E000;
/// Length of the internal `/lfs` volume (23 blocks of 4096 bytes).
pub const LFS_LEN: u32 = 0x0001_7000;
/// Erase block size (RRAM has no pages; the erase is emulated with 0xFF line writes).
pub const PAGE: u32 = crate::pure::window::PAGE;
/// Program granularity: one RRAM line.
pub const PROG: u32 = 16;
/// First byte of RAM the application may use (no MBR on this chip).
pub const RAM_START: u32 = 0x2000_0000;
/// End of RAM (exclusive).
pub const RAM_END: u32 = 0x2004_0000;
/// Lowest address that survives a soft reset (nothing wipes RAM on this chip).
pub const RETAINED_MIN: u32 = RAM_START;

const _: () = assert!(APP_END == BOND_START && BOND_START + BOND_LEN == LFS_START);
const _: () = assert!(
    LFS_START + LFS_LEN == 0x0016_5000,
    "/lfs ends where the FLPR/reserved area starts"
);
const _: () = assert!(LFS_LEN.is_multiple_of(PAGE) && BOND_LEN.is_multiple_of(PAGE));
// The build script's copy.
const _: () = assert!(parse_u32(env!("EM_NRF54L_APP_END")) == APP_END);
const _: () = assert!(parse_u32(env!("EM_NRF54L_BOND_START")) == BOND_START);
const _: () = assert!(parse_u32(env!("EM_NRF54L_RAM_START")) == RAM_START);
const _: () = assert!(parse_u32(env!("EM_NRF54L_RAM_END")) == RAM_END);
const _: () = assert!(parse_u32(env!("EM_NRF54L_RETAINED_MIN")) == RETAINED_MIN);
