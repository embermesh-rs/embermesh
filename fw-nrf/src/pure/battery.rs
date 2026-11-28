//! Battery arithmetic: `mV = raw * mult / 4096` (SAADC gain 1/6, internal reference, 12 bit).

/// Converts a raw 12-bit sample to millivolts: `raw * mult / 4096`, saturating at `u16::MAX`.
pub const fn battery_mv(raw: u16, mult: u32) -> u16 {
    let mv = raw as u32 * mult / 4096;
    if mv > u16::MAX as u32 {
        u16::MAX
    } else {
        mv as u16
    }
}

/// Averages raw samples, treating negative (noise below zero) as zero. `None` if there are none.
pub fn average_raw(samples: &[i16]) -> Option<u16> {
    if samples.is_empty() {
        return None;
    }
    let sum: i64 = samples.iter().map(|&s| i64::from(s.max(0))).sum();
    // At most `i16::MAX` per sample, so the average fits `u16`.
    u16::try_from(sum / i64::try_from(samples.len()).ok()?).ok()
}

#[cfg(all(test, not(target_os = "none")))]
mod tests {
    use super::*;

    #[test]
    fn converts_with_the_board_multipliers() {
        // Full scale (4095) on the T1 divider and a mid-scale XIAO reading.
        assert_eq!(battery_mv(4095, 17728), 17723);
        assert_eq!(battery_mv(1548, 10911), 4123);
        assert_eq!(battery_mv(0, 10911), 0);
    }

    #[test]
    fn saturates_instead_of_wrapping() {
        assert_eq!(battery_mv(u16::MAX, u32::MAX / 65_536), u16::MAX);
    }

    #[test]
    fn averages_and_clamps_negative_noise() {
        assert_eq!(average_raw(&[]), None);
        assert_eq!(average_raw(&[100, 200]), Some(150));
        assert_eq!(average_raw(&[-5, 10]), Some(5));
        assert_eq!(average_raw(&[-1; 8]), Some(0));
        assert_eq!(average_raw(&[4095; 8]), Some(4095));
        assert_eq!(average_raw(&[i16::MAX; 8]), Some(i16::MAX as u16));
    }
}
