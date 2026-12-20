//! The `wipe` tool image: a node-less image that erases a node's identity, contacts and bonds,
//! proves the flash is blank, and resets into the UF2 bootloader.
//!
//! It is flashed in place of the app (UF2 or DFU, app area only) and never runs a node: no
//! MPSL, no SoftDevice Controller, no radio, no BLE, no USB, no logging. On every boot it:
//!
//! 1. clears the same windows `maint` offers, through the same [`Hw`] (which refuses an offset
//!    outside its window): `/lfs` at 0xD4000, the bond store at 0xD0000 and, on a board that
//!    has external flash, the external flash. The erase order and the blank check are in
//!    [`crate::pure::wipe`];
//! 2. reads every byte of every window back and requires 0xFF;
//! 3. arms the UF2 bootloader (GPREGRET 0x57) and resets.
//!
//! If the flash cannot be cleared (three rounds of erase and read-back failed), or the board has
//! external flash that cannot be opened (the QSPI bring-up failed or the part did not answer
//! with the board's JEDEC id), it does not reset into the bootloader: it stops, so a drive that
//! never appears says the wipe did not finish instead of a drive that looks like success. A running watchdog is then no longer fed and
//! resets the chip, which tries again. A double tap on reset still reaches the bootloader.
//!
//! It never writes UICR and never touches the app area, the SoftDevice, the MBR or the
//! bootloader. Like `maint` it never starts a watchdog; if the bootloader left one running, the
//! flash calls feed it, and a timeout shorter than one NVMC page erase refuses the wipe.

use crate::board::BoardDef;
use crate::chip::wdt::kick;
use crate::maint::{Hw, MIN_WDT_MS, open_ext, to_bootloader, wdt_running, wdt_timeout_ms};
use crate::pure::maint::Flash;
use crate::pure::wipe::{ExtFlash, Plan, wipe};

/// Stops for good: the watchdog (if one runs) is not fed.
fn halt() -> ! {
    loop {
        cortex_m::asm::wfi();
    }
}

/// Brings the hardware up, wipes, and resets into the UF2 bootloader. Never returns.
///
/// `B` picks the board: its pins are parked first (as in every image) and the QSPI pins come
/// from it. Nothing else of the board is touched.
pub fn run<B: BoardDef>() -> ! {
    let p = embassy_nrf::init(crate::chip::irq::hal_config(&B::SPEC));
    crate::chip::irq::init_priorities();
    // The flash read-back must come from the flash, not from the instruction cache.
    embassy_nrf::pac::NVMC
        .icachecnf()
        .write(|w| w.set_cacheen(false));
    let (board, parts) = B::take(p);

    // An NVMC page erase takes up to 85 ms between feeds: a shorter running watchdog cannot be
    // covered, so nothing is erased.
    if wdt_running() && wdt_timeout_ms() < MIN_WDT_MS {
        halt();
    }
    kick();

    // A board that declares external flash must have it open: a wipe that skipped it would
    // leave its contacts and channels behind and still reset into the bootloader as if done.
    let ext_declared = parts.ext.is_some();
    let ext = open_ext(parts.ext);
    let ext_flash = ExtFlash::new(ext_declared, ext.is_some().then_some(crate::maint::EXT_LEN));
    let Ok(plan) = Plan::for_board(
        crate::chip::layout::LFS_LEN,
        crate::chip::layout::BOND_LEN,
        ext_flash,
    ) else {
        halt()
    };
    let mut hw = Hw {
        nvmc: crate::chip::raw_flash(parts.flash),
        ext,
    };
    let done = wipe(&mut hw, &plan).is_ok();
    hw.scrub();
    // The board's parked pins stay driven until the reset.
    core::mem::forget(board);
    if done { to_bootloader() } else { halt() }
}
