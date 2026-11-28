//! A 32-byte no-access MPU guard at the bottom of the main stack, and the stack high-water mark
//! from `cortex-m-rt`'s `paint-stack` (P4-DESIGN section 4).
//!
//! `build.rs` makes the stack a fixed block at the top of RAM (`_stack_end`..`_stack_start`).
//! The lowest 32 bytes become a no-access MPU region: a stack overflow touches them, takes a
//! fault (a HardFault; see `boot.rs`) and resets with a panic marker instead of silently
//! corrupting statics. MPSL, the SoftDevice Controller and the radio executor do not use the MPU.

use core::ptr::addr_of;

use cortex_m::peripheral::MPU;

use crate::pure::fault_guard;

unsafe extern "C" {
    /// Lowest address of the stack (from the linker script).
    static _stack_end: u32;
    /// One past the highest address of the stack (the initial MSP).
    static _stack_start: u32;
}

/// Size of the guard region in bytes (the MPU's smallest region).
pub const GUARD_BYTES: u32 = 32;
/// The value `cortex-m-rt` paints the stack with.
const PAINT: u32 = 0xCCCC_CCCC;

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

/// Programs MPU region 0 as a no-access guard over the lowest [`GUARD_BYTES`] of the stack and
/// enables the MPU (privileged code keeps the default memory map).
pub fn install() {
    let (end, _) = bounds();
    // The region base must be aligned to its size.
    let base = end.next_multiple_of(GUARD_BYTES);
    // RASR: XN | AP = 0b000 (no access) | SIZE = log2(32) - 1 = 4 | ENABLE.
    const RASR: u32 = (1 << 28) | (4 << 1) | 1;
    // CTRL: ENABLE | PRIVDEFENA.
    const CTRL: u32 = 0b101;
    // SAFETY: the MPU register block is at its architected address; this runs once at boot in
    // privileged thread mode before any task starts, so nothing else programs the MPU. Region 0
    // covers 32 bytes of RAM that the linker script reserves as the stack bottom and that no
    // static lives in, and PRIVDEFENA keeps every other address accessible, so only a stack
    // overflow can fault.
    unsafe {
        let mpu = &*MPU::PTR;
        mpu.ctrl.write(0);
        mpu.rnr.write(0);
        mpu.rbar.write(base);
        mpu.rasr.write(RASR);
        mpu.ctrl.write(CTRL);
    }
    cortex_m::asm::dsb();
    cortex_m::asm::isb();
}

/// Whether this image has set up its runtime: `install` has enabled the MPU since the last reset
/// (`MPU_CTRL` is zero out of reset) and the stack pointer lies in this image's stack. False in
/// the probe-rs flash loader's breakpoint HardFault, which enters the new image's handler before
/// its startup has zeroed `.bss` (U7 bug 1). No RAM flag is used: RAM keeps its value across the
/// reset that precedes a download, while the MPU does not.
pub fn runtime_live() -> bool {
    let (end, start) = bounds();
    // SAFETY: the MPU register block is at its architected address; this only reads `CTRL`.
    let mpu_on = unsafe { (*MPU::PTR).ctrl.read() } & 1 != 0;
    fault_guard::runtime_live(mpu_on, cortex_m::register::msp::read(), end, start)
}

/// Bytes of stack used so far: the distance from the top of the stack to the lowest word that is
/// no longer paint. A lower bound of the real depth (a frame may leave paint-valued words).
pub fn high_water_bytes() -> u32 {
    let (end, start) = bounds();
    let mut addr = end.next_multiple_of(GUARD_BYTES) + GUARD_BYTES;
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
