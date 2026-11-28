//! nRF54L crystal load capacitor codes from the FICR trim words (Zephyr `soc/nordic/nrf54l/soc.c`,
//! the nRF54L15 product specification formulas), and the debugger-reset rule of `soc::pre_init`.
//! Pure.
//!
//! The FICR word layout (`XOSC32KTRIM`, `XOSC32MTRIM`): SLOPE in bits 0..9 (two's complement),
//! OFFSET in bits 16..26.

/// Width of the LFXO `XOSC32KI.INTCAP` field (5 bits).
pub const LFXO_INTCAP_MAX: u32 = 0x1F;
/// Width of the HFXO `XOSC32M.CONFIG.INTCAP` field (6 bits).
pub const HFXO_INTCAP_MAX: u32 = 0x3F;

/// Sign-extends the 9-bit SLOPE field of a trim word.
fn slope(trim: u32) -> i64 {
    i64::from(((trim & 0x1FF) as i32) << 23 >> 23)
}

/// The 10-bit OFFSET field of a trim word.
fn offset(trim: u32) -> i64 {
    i64::from((trim >> 16) & 0x3FF)
}

/// `num / den` rounded half up, for `num >= 0`.
fn round_div(num: i64, den: i64) -> i64 {
    let q = num / den;
    if num % den >= den / 2 { q + 1 } else { q }
}

/// The LFXO INTCAP code for `ff` femtofarads of load capacitance, or `None` if the value is
/// outside what the formula covers or the field holds (the register then keeps its reset value).
///
/// Zephyr: `mid = (2 * ff - 12000) * (slope + 392) + (offset << 3) * 1000`, the code is
/// `mid / 512000`, rounded half up.
pub fn lfxo_intcap(trim: u32, ff: u32) -> Option<u8> {
    let ff = i64::from(ff);
    if ff < 6_000 {
        return None;
    }
    let mid = (2 * ff - 12_000) * (slope(trim) + 392) + (offset(trim) << 3) * 1000;
    if mid < 0 {
        return None;
    }
    let cap = round_div(mid, 512_000);
    u8::try_from(cap)
        .ok()
        .filter(|&c| u32::from(c) <= LFXO_INTCAP_MAX)
}

/// The HFXO INTCAP code for `ff` femtofarads of load capacitance, or `None` if the value is
/// outside what the formula covers or the field holds.
///
/// Zephyr: `mid = ((ff - 5500) * (slope + 791) + (offset << 2) * 1000) >> 8`, the code is
/// `mid / 1000`, rounded half up.
pub fn hfxo_intcap(trim: u32, ff: u32) -> Option<u8> {
    let ff = i64::from(ff);
    if ff < 5_500 {
        return None;
    }
    let mid = ((ff - 5_500) * (slope(trim) + 791) + (offset(trim) << 2) * 1000) >> 8;
    if mid < 0 {
        return None;
    }
    let cap = round_div(mid, 1000);
    u8::try_from(cap)
        .ok()
        .filter(|&c| u32::from(c) <= HFXO_INTCAP_MAX)
}

/// RESETREAS bits of a reset a debugger caused: CTRLAPSOFT, CTRLAPHARD, CTRLAPPIN (bits 3..5)
/// and SREQ (bit 6, `SYSRESETREQ`, which `probe-rs reset` uses; our own reboots too).
pub const DEBUGGER_RESETS: u32 = 0x78;

/// Whether `soc::pre_init` must reset once more before running (D173): the boot follows a
/// debugger or software reset (`reason` has a [`DEBUGGER_RESETS`] bit) and the previous boot was
/// not already that extra reset (`marked`). A boot after the debugger's reset would leave SWD
/// unreachable in idle until a power cycle (U0); the second boot runs without a probe session.
pub fn needs_rereset(reason: u32, marked: bool) -> bool {
    !marked && reason & DEBUGGER_RESETS != 0
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The XIAO nRF54L15 of U0 (FICR INFO var1 0x1C, var2 0x02).
    const KTRIM: u32 = 0x0129_0001;
    const MTRIM: u32 = 0x01F0_003F;

    #[test]
    fn u0_board_values_at_16000_ff() {
        // U0-FINDINGS R3: Zephyr's formulas and a hand calculation give 20 and 43.
        assert_eq!(lfxo_intcap(KTRIM, 16_000), Some(20));
        assert_eq!(hfxo_intcap(MTRIM, 16_000), Some(43));
    }

    #[test]
    fn negative_slope_is_sign_extended() {
        // SLOPE 0x1FF is -1, not 511.
        assert_eq!(slope(0x0000_01FF), -1);
        assert_eq!(slope(0x0000_0100), -256);
        assert_eq!(slope(0x0000_00FF), 255);
        // (2*16000-12000) * 391 / 512000 = 15.27 -> 15.
        assert_eq!(lfxo_intcap(0x0000_01FF, 16_000), Some(15));
    }

    #[test]
    fn below_the_formula_range_is_none() {
        assert_eq!(lfxo_intcap(KTRIM, 5_999), None);
        assert_eq!(hfxo_intcap(MTRIM, 5_499), None);
        assert_eq!(lfxo_intcap(KTRIM, 0), None);
        assert_eq!(hfxo_intcap(MTRIM, 0), None);
    }

    #[test]
    fn the_lowest_capacitance_is_the_offset_term() {
        // ff at the formula's zero: only the offset term is left.
        // LFXO: (0x129 << 3) * 1000 / 512000 = 4.64 -> 5.
        assert_eq!(lfxo_intcap(KTRIM, 6_000), Some(5));
        // HFXO: ((0x1F0 << 2) * 1000) >> 8 = 7750 -> 7.75 -> 8.
        assert_eq!(hfxo_intcap(MTRIM, 5_500), Some(8));
    }

    #[test]
    fn codes_beyond_the_field_are_none() {
        // A huge capacitance overflows the 5- and 6-bit fields.
        assert_eq!(lfxo_intcap(KTRIM, 100_000), None);
        assert_eq!(hfxo_intcap(MTRIM, 100_000), None);
        assert_eq!(lfxo_intcap(KTRIM, u32::MAX), None);
        assert_eq!(hfxo_intcap(MTRIM, u32::MAX), None);
    }

    #[test]
    fn rounding_is_half_up() {
        assert_eq!(round_div(255_999, 512_000), 0);
        assert_eq!(round_div(256_000, 512_000), 1);
        assert_eq!(round_div(1499, 1000), 1);
        assert_eq!(round_div(1500, 1000), 2);
    }

    #[test]
    fn rereset_after_debugger_and_software_resets_only() {
        // SREQ (probe-rs reset, our own reboot) and each CTRL-AP reset.
        for bit in 3..=6 {
            assert!(needs_rereset(1 << bit, false), "bit {bit}");
        }
        // Pin, watchdogs, lockup, wake from OFF, power-on: never.
        for bit in [0, 1, 2, 7, 8, 9, 10, 11, 12, 13] {
            assert!(!needs_rereset(1 << bit, false), "bit {bit}");
        }
        assert!(!needs_rereset(0, false));
        // The boot after the extra reset sees SREQ again but is marked: no loop.
        assert!(!needs_rereset(1 << 6, true));
        assert!(!needs_rereset(DEBUGGER_RESETS, true));
    }
}
