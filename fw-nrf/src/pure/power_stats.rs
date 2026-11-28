//! Arithmetic of the `dev-stats` power line.

/// CPU active time as tenths of a percent: `cycles` counted by the DWT cycle counter (which
/// stops while the core sleeps in WFE/WFI) over `elapsed_ms` at `cpu_hz`. Saturates at 1000;
/// 0 for an empty interval.
pub const fn active_permille(cycles: u32, elapsed_ms: u32, cpu_hz: u32) -> u32 {
    let total = elapsed_ms as u64 * (cpu_hz / 1000) as u64;
    if total == 0 {
        return 0;
    }
    let p = cycles as u64 * 1000 / total;
    if p > 1000 { 1000 } else { p as u32 }
}

/// Events per second as tenths, for `count` events over `elapsed_ms`; 0 for an empty interval.
pub const fn per_second_x10(count: u32, elapsed_ms: u32) -> u32 {
    if elapsed_ms == 0 {
        return 0;
    }
    let r = count as u64 * 10_000 / elapsed_ms as u64;
    if r > u32::MAX as u64 {
        u32::MAX
    } else {
        r as u32
    }
}

#[cfg(all(test, not(target_os = "none")))]
mod tests {
    use super::*;

    #[test]
    fn active_permille_is_cycles_over_available_cycles() {
        // 64 MHz for 60 s = 3.84e9 cycles, which wraps a u32; the caller passes the wrapping
        // delta of a minute that was 5 % busy: 192e6 cycles.
        assert_eq!(active_permille(192_000_000, 60_000, 64_000_000), 50);
        assert_eq!(active_permille(0, 60_000, 64_000_000), 0);
        assert_eq!(active_permille(64_000, 1, 64_000_000), 1000);
        // More cycles than time allows (a clock mismatch) saturates; an empty interval is 0.
        assert_eq!(active_permille(u32::MAX, 10, 64_000_000), 1000);
        assert_eq!(active_permille(5, 0, 64_000_000), 0);
        assert_eq!(active_permille(5, 10, 0), 0);
    }

    #[test]
    fn per_second_x10_has_one_decimal() {
        assert_eq!(per_second_x10(125, 60_000), 20);
        assert_eq!(per_second_x10(1, 60_000), 0);
        assert_eq!(per_second_x10(6, 60_000), 1);
        assert_eq!(per_second_x10(10, 0), 0);
        assert_eq!(per_second_x10(u32::MAX, 1), u32::MAX);
    }
}
