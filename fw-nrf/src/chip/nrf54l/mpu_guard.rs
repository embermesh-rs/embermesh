//! The main stack limit (ARMv8-M `MSPLIM`) with a guard band for the fault handler, and the
//! stack high-water mark from `cortex-m-rt`'s `paint-stack` (P7-DESIGN I8; the v7-M MPU guard of
//! the nRF52 has the same role).
//!
//! `build.rs` makes the stack a fixed block at the top of RAM (`_stack_end`..`_stack_start`), with
//! the retained block just below it. `MSPLIM` is set [`GUARD_BYTES`] above `_stack_end`: a push
//! below it is not performed and raises a stack-overflow UsageFault (STKOF), which escalates to
//! HardFault (UsageFault is not enabled). `CCR.STKOFHFNMIGN` lets the HardFault handler (and
//! NMI) ignore the limit, so `record_and_reset` runs in the guard band, which is real stack: the
//! retained block below `_stack_end` is never stacked into.

use core::ptr::addr_of;

use cortex_m::peripheral::SCB;

use crate::pure::fault_guard;

unsafe extern "C" {
    /// Lowest address of the stack (from the linker script).
    static _stack_end: u32;
    /// One past the highest address of the stack (the initial MSP).
    static _stack_start: u32;
}

/// Bytes of stack below the limit, left for the HardFault handler: the exception frame with the
/// FP context (eabihf: up to 104 bytes, twice if a fault nests) plus `record_and_reset`.
pub const GUARD_BYTES: u32 = 1024;
/// The value `cortex-m-rt` paints the stack with.
const PAINT: u32 = 0xCCCC_CCCC;
/// `SCB.CCR.STKOFHFNMIGN`: HardFault and NMI ignore the stack limit.
const CCR_STKOFHFNMIGN: u32 = 1 << 10;

/// The stack bounds `(lowest address, one past the highest)`.
fn bounds() -> (u32, u32) {
    // Both are linker-defined symbols; only their addresses are taken, never their values.
    (addr_of!(_stack_end) as u32, addr_of!(_stack_start) as u32)
}

/// Total stack size in bytes.
pub fn stack_bytes() -> u32 {
    let (end, start) = bounds();
    start - end
}

/// Lets HardFault ignore the limit, then sets `MSPLIM` to `_stack_end + GUARD_BYTES` (8-byte
/// aligned, as the register requires).
pub fn install() {
    let (end, _) = bounds();
    let limit = (end + GUARD_BYTES).next_multiple_of(8);
    // SAFETY: SCB is the architected System Control Block; this runs once at boot in privileged
    // thread mode before any task or interrupt starts, so nothing else writes CCR. Setting
    // STKOFHFNMIGN only relaxes the limit check for HardFault and NMI.
    unsafe { (*SCB::PTR).ccr.modify(|r| r | CCR_STKOFHFNMIGN) };
    cortex_m::asm::dsb();
    cortex_m::asm::isb();
    // SAFETY: the current SP is far above `limit` (`main` has just started on a stack that
    // begins at `_stack_start`, `stack_bytes()` above `_stack_end`), so the new limit does not
    // fault the running code; MSPLIM only bounds future pushes, which is the point. PSP is not
    // used by this firmware.
    unsafe { cortex_m::register::msplim::write(limit) };
    cortex_m::asm::isb();
}

/// Whether this image has set up its runtime: `install` has run since the last reset (`MSPLIM`
/// is zero out of reset, and `install` sets it first thing in `early_init`) and the stack pointer
/// lies in this image's stack. False in the probe-rs flash loader's breakpoint HardFault, which
/// enters the new image's handler before its startup has zeroed `.bss` (U7 bug 1).
pub fn runtime_live() -> bool {
    let (end, start) = bounds();
    fault_guard::runtime_live(
        cortex_m::register::msplim::read() != 0,
        cortex_m::register::msp::read(),
        end,
        start,
    )
}

/// Bytes of stack used so far: the distance from the top of the stack to the lowest word that is
/// no longer paint, above the guard band. A lower bound of the real depth (a frame may leave
/// paint-valued words).
pub fn high_water_bytes() -> u32 {
    let (end, start) = bounds();
    let mut addr = (end + GUARD_BYTES).next_multiple_of(8);
    while addr < start {
        // SAFETY: `addr` is a 4-aligned address inside `_stack_end.._stack_start`, which is RAM
        // owned by the stack; reading it (even below the stack pointer) has no side effect.
        let word = unsafe { core::ptr::read_volatile(addr as *const u32) };
        if word != PAINT {
            break;
        }
        addr += 4;
    }
    start - addr
}
