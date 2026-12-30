//! ZephCore-only extensions.
//!
//! Pure, host-testable logic. Times are wrapping `u32` milliseconds compared with `wrapping_sub`.

pub mod battery_curve;
pub mod contention;
pub mod dead_pair;
pub mod flood_retry;
pub mod image_cal;
pub mod lbt_backoff;
pub mod low_batt;
pub mod power_policy;
pub mod rate_limiter;
pub mod req_limit;
pub mod timesync;
pub mod twin_guard;

/// "No deadline pending" for the `ms_until_*` queries (`Maintenance.h`). Deliberately not
/// `u32::MAX`, so callers can add slack to a deadline without wrapping.
pub const MAINTENANCE_IDLE: u32 = 0x7FFF_FFFF;

/// Folds one deadline into a running minimum (`maintenanceSooner`).
pub const fn maintenance_sooner(a: u32, b: u32) -> u32 {
    if a < b { a } else { b }
}

/// Milliseconds from `now_ms` until `deadline_ms`; 0 once passed, saturating at
/// [`MAINTENANCE_IDLE`]. Wrap-safe (`maintenanceUntil`).
pub const fn maintenance_until(now_ms: u32, deadline_ms: u32) -> u32 {
    let remaining = deadline_ms.wrapping_sub(now_ms) as i32;
    if remaining <= 0 {
        0
    } else if (remaining as u32) < MAINTENANCE_IDLE {
        remaining as u32
    } else {
        MAINTENANCE_IDLE
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// UNIT-TIME-001.
    #[test]
    fn unit_time_001_maintenance_wrap() {
        assert_eq!(maintenance_until(100, 101), 1);
        assert_eq!(maintenance_until(100, 100), 0);
        assert_eq!(maintenance_until(100, 99), 0);
        assert_eq!(maintenance_until(0xFFFF_FFF0, 0x10), 32);
        assert_eq!(maintenance_until(0x10, 0xFFFF_FFF0), 0);
        assert_eq!(maintenance_sooner(MAINTENANCE_IDLE, 32), 32);
        assert_eq!(maintenance_sooner(0, MAINTENANCE_IDLE), 0);
    }
}
