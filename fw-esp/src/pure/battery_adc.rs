//! The battery reading of the boards with a divider on an ADC1 pad: the Heltec WiFi LoRa 32 boards
//! (GPIO1, ADC1 channel 0, behind a 100k/390k divider, optionally gated by the ADC control line
//! on GPIO37) and the LilyGo T-Beam 1W (GPIO4, ADC1 channel 3, behind a 300k/150k divider on its
//! 2S pack).
//!
//! The conversion is MeshCore's, reproduced step by step so both firmwares report the same
//! millivolts for the same pad voltage. Arduino's `analogRead` is the uncalibrated 12-bit
//! conversion at the default 11 dB; the ADC applies the eFuse initial code, as
//! `chip::adc1_oneshot` does.
//!
//! - Heltec ([`AdcScale::Meshcore10Bit`]): MeshCore (`HeltecV3Board::getBattMilliVolts`) sets
//!   `analogReadResolution(10)`, averages eight `analogRead` calls (integer division) and returns
//!   `ADC_MULTIPLIER * (3.3 / 1024.0) * raw * 1000`, truncated to `uint16_t`. The same sums on
//!   `raw >> 2` of each sample give the same number, and the multiplier (5.42 on the V3 and V4,
//!   5.0715 on the V4-R8) keeps absorbing the divider's loaded ratio and the ADC's real full
//!   scale, as it does in MeshCore.
//! - T-Beam 1W ([`AdcScale::Meshcore12Bit`]): MeshCore (`TBeam1WBoard::getBattMilliVolts`)
//!   averages eight 12-bit `analogRead` calls (integer division) and returns
//!   `raw * 3300 * ADC_MULTIPLIER / 4095` (multiplier 3.0), truncated. The reading is the pack's
//!   voltage (two cells, 6.0 to 8.4 V), as MeshCore reports it.
//!
//! The eFuse-calibrated pad voltage is only logged, for comparison.

/// How the divider is switched on for a reading.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AdcCtrl {
    /// No control line (the V4-R8: GPIO37 is a PSRAM pad there, never touched).
    None,
    /// GPIO37 is high while reading, low otherwise (the V4).
    ActiveHigh,
    /// GPIO37's polarity differs between hardware revisions: read it once as an input at boot
    /// ([`probe_active_high`]), as MeshCore does (the V3).
    Probe,
}

/// How the raw samples become millivolts: MeshCore's arithmetic for the board.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AdcScale {
    /// The Heltec boards: 10-bit samples, `multiplier * 3.3 / 1024 * raw * 1000`.
    Meshcore10Bit,
    /// The T-Beam 1W: 12-bit samples, `raw * 3300 * multiplier / 4095`.
    Meshcore12Bit,
}

/// A board's battery divider on an ADC1 pad.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BatterySpec {
    /// MeshCore's `ADC_MULTIPLIER` in ten-thousandths (5.42 is 54 200).
    pub multiplier_e4: u32,
    /// How the divider is switched on.
    pub ctrl: AdcCtrl,
    /// The ADC1 channel of the pad ([`CHANNEL_GPIO1`] or [`CHANNEL_GPIO4`]).
    pub channel: u8,
    /// MeshCore's conversion for the board.
    pub scale: AdcScale,
}

/// ADC1 channel of GPIO1 (the Heltec boards).
pub const CHANNEL_GPIO1: u8 = 0;
/// ADC1 channel of GPIO4 (the T-Beam 1W).
pub const CHANNEL_GPIO4: u8 = 3;
/// Conversions averaged per reading (MeshCore's loop).
pub const SAMPLES: usize = 8;
/// Seconds between readings.
pub const PERIOD_SECS: u64 = 30;
/// Milliseconds the divider is on before the first conversion.
// UNCERTAIN: MeshCore's V3 reads at once after switching the line; the V4's source was not
// available. The wait only lengthens the divider's on-time (about 9 uA for 50 ms every 30 s) and
// lets the node settle through any filter capacitor; it has not been measured on a board.
pub const SETTLE_MS: u64 = 50;
/// A cell voltage below this is no battery (or a broken reading): reported as none.
pub const MIN_CELL_MV: u16 = 1000;

/// MeshCore's multiplier on the V3 and V4 (`ADC_MULTIPLIER 5.42`).
pub const MULTIPLIER_E4_V3_V4: u32 = 54_200;
/// MeshCore's multiplier on the V4-R8 (`-D ADC_MULTIPLIER=5.0715f`).
pub const MULTIPLIER_E4_V4R8: u32 = 50_715;
/// MeshCore's multiplier on the T-Beam 1W (`ADC_MULTIPLIER 3.0`, the 300k/150k divider).
pub const MULTIPLIER_E4_TBEAM_1W: u32 = 30_000;

/// Whether GPIO37 is active high, from the level read at boot with the pin an input: a high
/// reading means active low (V3.0 and V3.1), a low one active high (V3.2), as MeshCore's
/// `adc_active_state = !digitalRead(PIN_ADC_CTRL)`.
pub const fn probe_active_high(read_high: bool) -> bool {
    !read_high
}

/// The level GPIO37 is driven to while reading (`active`) or between readings, given its polarity.
pub const fn ctrl_level_high(active_high: bool, reading: bool) -> bool {
    active_high == reading
}

/// The mean of the raw 12-bit samples as MeshCore's 10-bit `analogRead` calls would give it:
/// every sample shifted right by two, summed, divided by the count (floor). `None` when empty.
pub fn mean_raw10(raw12: &[u16]) -> Option<u16> {
    let n = u32::try_from(raw12.len()).ok().filter(|&n| n > 0)?;
    let sum: u32 = raw12.iter().map(|&r| u32::from(r.min(0xFFF) >> 2)).sum();
    u16::try_from(sum / n).ok()
}

/// The cell voltage in mV for a 10-bit mean `raw10`:
/// `multiplier * 3.3 / 1024 * raw10 * 1000`, truncated, in integers.
pub fn meshcore_mv(multiplier_e4: u32, raw10: u16) -> u16 {
    let mv = u64::from(multiplier_e4) * 3300 * u64::from(raw10) / (1024 * 10_000);
    u16::try_from(mv).unwrap_or(u16::MAX)
}

/// The mean of the raw 12-bit samples as MeshCore's 12-bit `analogRead` calls would give it:
/// summed, divided by the count (floor). `None` when empty.
pub fn mean_raw12(raw12: &[u16]) -> Option<u16> {
    let n = u32::try_from(raw12.len()).ok().filter(|&n| n > 0)?;
    let sum: u32 = raw12.iter().map(|&r| u32::from(r.min(0xFFF))).sum();
    u16::try_from(sum / n).ok()
}

/// The pack voltage in mV for a 12-bit mean `raw12`: `raw * 3300 * multiplier / 4095`,
/// truncated, in integers.
pub fn meshcore12_mv(multiplier_e4: u32, raw12: u16) -> u16 {
    let mv = u64::from(raw12) * 3300 * u64::from(multiplier_e4) / (4095 * 10_000);
    u16::try_from(mv).unwrap_or(u16::MAX)
}

/// The battery voltage for the raw 12-bit samples of one reading, `None` for no samples or below
/// [`MIN_CELL_MV`].
pub fn cell_mv(spec: &BatterySpec, raw12: &[u16]) -> Option<u16> {
    let mv = match spec.scale {
        AdcScale::Meshcore10Bit => meshcore_mv(spec.multiplier_e4, mean_raw10(raw12)?),
        AdcScale::Meshcore12Bit => meshcore12_mv(spec.multiplier_e4, mean_raw12(raw12)?),
    };
    (mv >= MIN_CELL_MV).then_some(mv)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// MeshCore's expression in floating point.
    fn reference(mult: f64, raw: u32) -> u16 {
        ((mult * (3.3 / 1024.0) * f64::from(raw)) * 1000.0) as u16
    }

    #[test]
    fn matches_meshcore_for_a_few_raw_values() {
        // 5.42 * 3.3 / 1024 * 1000 = 17.4676 mV per count.
        for (raw, mv) in [
            (0, 0),
            (1, 17),
            (100, 1746),
            (240, 4192),
            (241, 4209),
            (1023, 17868),
        ] {
            assert_eq!(meshcore_mv(MULTIPLIER_E4_V3_V4, raw), mv, "raw {raw}");
        }
        // 5.0715 * 3.3 / 1024 * 1000 = 16.3441 mV per count.
        for (raw, mv) in [(100, 1634), (257, 4200), (1023, 16719)] {
            assert_eq!(meshcore_mv(MULTIPLIER_E4_V4R8, raw), mv, "raw {raw}");
        }
    }

    #[test]
    fn matches_meshcore_float_for_every_raw_value() {
        for (e4, mult) in [(MULTIPLIER_E4_V3_V4, 5.42), (MULTIPLIER_E4_V4R8, 5.0715)] {
            for raw in 0..1024u16 {
                let want = reference(mult, u32::from(raw));
                let got = meshcore_mv(e4, raw);
                // The same product; floating-point rounding may move an exact boundary by 1.
                assert!(got.abs_diff(want) <= 1, "{mult} raw {raw}: {got} vs {want}");
            }
        }
    }

    #[test]
    fn samples_are_shifted_to_ten_bits_before_averaging() {
        assert_eq!(mean_raw10(&[]), None);
        assert_eq!(mean_raw10(&[0xFFF]), Some(1023));
        assert_eq!(mean_raw10(&[3]), Some(0));
        assert_eq!(mean_raw10(&[4]), Some(1));
        // Each sample is shifted first (3 -> 0, 7 -> 1), the sum divided by the count (floor).
        assert_eq!(mean_raw10(&[3, 7]), Some(0));
        assert_eq!(mean_raw10(&[7, 7, 7, 7, 7, 7, 7, 8]), Some(1));
        assert_eq!(mean_raw10(&[0x340; SAMPLES]), Some(0xD0));
        // A value above 12 bits cannot come from the ADC; it is capped, never overflows.
        assert_eq!(mean_raw10(&[u16::MAX; 64]), Some(1023));
    }

    #[test]
    fn a_reading_needs_samples_and_a_battery() {
        let v3 = BatterySpec {
            multiplier_e4: MULTIPLIER_E4_V3_V4,
            ctrl: AdcCtrl::Probe,
            channel: CHANNEL_GPIO1,
            scale: AdcScale::Meshcore10Bit,
        };
        assert_eq!(cell_mv(&v3, &[]), None);
        // Nothing connected: the pad sits near 0 V.
        assert_eq!(cell_mv(&v3, &[0; SAMPLES]), None);
        assert_eq!(cell_mv(&v3, &[200; SAMPLES]), None);
        // About 4.2 V: raw12 960 is raw10 240.
        assert_eq!(cell_mv(&v3, &[960; SAMPLES]), Some(4192));
        // The largest input stays inside u16.
        assert_eq!(cell_mv(&v3, &[0xFFF; SAMPLES]), Some(17868));
    }

    #[test]
    fn the_v3_polarity_follows_the_level_read_at_boot() {
        // High at boot: active low (V3.0, V3.1). Low at boot: active high (V3.2).
        assert!(!probe_active_high(true));
        assert!(probe_active_high(false));
        for active_high in [false, true] {
            // Active while reading, the opposite level between reads.
            assert_eq!(ctrl_level_high(active_high, true), active_high);
            assert_eq!(ctrl_level_high(active_high, false), !active_high);
        }
        // The V4's fixed polarity: high while reading, low otherwise.
        assert!(ctrl_level_high(true, true));
        assert!(!ctrl_level_high(true, false));
    }

    /// MeshCore's T-Beam 1W expression in floating point.
    fn reference12(mult: f64, raw: u32) -> u16 {
        (f64::from(raw) * 3300.0 * mult / 4095.0) as u16
    }

    #[test]
    fn the_tbeam_1w_reads_its_2s_pack_as_meshcore() {
        for raw in 0..4096u16 {
            let want = reference12(3.0, u32::from(raw));
            let got = meshcore12_mv(MULTIPLIER_E4_TBEAM_1W, raw);
            assert!(got.abs_diff(want) <= 1, "raw {raw}: {got} vs {want}");
        }
        let tb = BatterySpec {
            multiplier_e4: MULTIPLIER_E4_TBEAM_1W,
            ctrl: AdcCtrl::None,
            channel: CHANNEL_GPIO4,
            scale: AdcScale::Meshcore12Bit,
        };
        assert_eq!(cell_mv(&tb, &[]), None);
        assert_eq!(cell_mv(&tb, &[0; SAMPLES]), None);
        // A full 2S pack (8.4 V) is 2.8 V at the pad, about raw 3475; an empty one (6.0 V) 2.0 V.
        assert_eq!(cell_mv(&tb, &[3475; SAMPLES]), Some(8401));
        assert_eq!(cell_mv(&tb, &[2482; SAMPLES]), Some(6000));
        // 12-bit samples are averaged unshifted (floor), unlike the Heltec's 10-bit ones.
        assert_eq!(mean_raw12(&[3, 4]), Some(3));
        assert_eq!(mean_raw12(&[u16::MAX; 64]), Some(4095));
        assert_eq!(cell_mv(&tb, &[0xFFF; SAMPLES]), Some(9900));
    }
}
