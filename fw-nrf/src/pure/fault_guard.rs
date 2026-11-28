//! Whether this image's runtime is live, for the fault and panic paths (U7 bug 1).
//!
//! probe-rs's flash loader ends on a breakpoint that escalates to a HardFault, and the CPU then
//! vectors into the *newly written* image's handler before that image's startup has zeroed
//! `.bss`: the statics the handler reads (`CONSECUTIVE_PANICS`, `LAST_SECS`, `LAST_AT_MS`) hold
//! leftovers. A handler running in that state must write nothing and just reset.

/// Whether the fault path may trust this image's statics: the chip's stack guard has been
/// installed by `early_init` (`MSPLIM != 0` on the nRF54L, MPU enabled on the nRF52; any reset
/// clears both, and the SWD loader never sets them), and `sp` lies inside the image's own stack
/// `stack_end..=stack_start` (the loader runs on a stack of its own, in low RAM).
pub const fn runtime_live(
    guard_installed: bool,
    sp: u32,
    stack_end: u32,
    stack_start: u32,
) -> bool {
    guard_installed && sp >= stack_end && sp <= stack_start
}

#[cfg(test)]
mod tests {
    use super::*;

    const END: u32 = 0x2003_0000;
    const START: u32 = 0x2003_9FE0;

    #[test]
    fn live_needs_guard_and_a_stack_pointer_in_the_stack() {
        assert!(runtime_live(true, END + 0x400, END, START));
        assert!(!runtime_live(false, END + 0x400, END, START));
    }

    #[test]
    fn stack_bounds_are_inclusive() {
        assert!(runtime_live(true, END, END, START));
        assert!(runtime_live(true, START, END, START));
        assert!(!runtime_live(true, END - 1, END, START));
        assert!(!runtime_live(true, START + 1, END, START));
    }

    #[test]
    fn the_flash_loader_state_is_not_live() {
        // probe-rs: loader stack in low RAM, guard never installed.
        assert!(!runtime_live(false, 0x2000_0400, END, START));
        // Even with a guard that reads as installed, a loader SP outside the stack is refused.
        assert!(!runtime_live(true, 0x2000_0400, END, START));
        assert!(!runtime_live(true, 0, END, START));
        assert!(!runtime_live(true, u32::MAX, END, START));
    }
}
