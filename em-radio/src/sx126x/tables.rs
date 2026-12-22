//! SX126x parameter tables and encodings. Pure, host-tested.

use super::regs::*;
use crate::types::{Irq, LoraChipKind, PaMode};

/// Bandwidths the SX126x supports, in Hz, with their SetModulationParams code
/// (Table 13-47).
pub const BANDWIDTHS: [(u32, u8); 10] = [
    (7_812, 0x00),
    (10_417, 0x08),
    (15_625, 0x01),
    (20_833, 0x09),
    (31_250, 0x02),
    (41_667, 0x0A),
    (62_500, 0x03),
    (125_000, 0x04),
    (250_000, 0x05),
    (500_000, 0x06),
];

/// SetModulationParams bandwidth code for `bw_hz`, if supported.
pub fn bw_code(bw_hz: u32) -> Option<u8> {
    BANDWIDTHS
        .iter()
        .find(|(hz, _)| *hz == bw_hz)
        .map(|&(_, code)| code)
}

/// DIO3 TCXO voltage code (Table 13-35).
pub fn tcxo_voltage_code(mv: u16) -> Option<u8> {
    match mv {
        1600 => Some(0x00),
        1700 => Some(0x01),
        1800 => Some(0x02),
        2200 => Some(0x03),
        2400 => Some(0x04),
        2700 => Some(0x05),
        3000 => Some(0x06),
        3300 => Some(0x07),
        _ => None,
    }
}

/// CalibrateImage band bytes for a frequency (§9.2.1, Table 9-2).
pub fn image_cal_band(freq_hz: u32) -> [u8; 2] {
    match freq_hz {
        f if f > 900_000_000 => [0xE1, 0xE9],
        f if f > 850_000_000 => [0xD7, 0xDB],
        f if f > 770_000_000 => [0xC1, 0xC5],
        f if f > 460_000_000 => [0x75, 0x81],
        _ => [0x6B, 0x6F],
    }
}

/// SetRfFrequency word: freq × 2^25 / 32 MHz.
pub fn rf_freq_word(freq_hz: u32) -> u32 {
    ((u64::from(freq_hz) << 25) / 32_000_000) as u32
}

/// Two sync-word register bytes for a one-byte LoRa sync word, with the
/// control nibbles 0x4 RadioLib uses (0x12 -> 0x1424, 0x34 -> 0x3444).
pub fn sync_word_regs(sw: u8) -> [u8; 2] {
    [(sw & 0xF0) | 0x04, ((sw & 0x0F) << 4) | 0x04]
}

/// CAD symbol-count code (Table 13-79).
pub fn cad_symbols_code(symbols: u8) -> Option<u8> {
    match symbols {
        1 => Some(0x00),
        2 => Some(0x01),
        4 => Some(0x02),
        8 => Some(0x03),
        16 => Some(0x04),
        _ => None,
    }
}

/// Symbol count ZephCore runs CAD with.
pub const DEFAULT_CAD_SYMBOLS: u8 = 4;
/// cadDetMin ZephCore pins everywhere.
pub const DEFAULT_CAD_DET_MIN: u8 = 10;
/// Lowest detPeak the adaptive offset may reach (two above detMin).
pub const CAD_PEAK_MIN: u8 = 12;
/// Highest detPeak the adaptive offset may reach.
pub const CAD_PEAK_MAX: u8 = 48;

/// Base CAD detPeak for SF/BW/symbol count: Semtech LoRa Basics Modem's
/// bandwidth brackets, BW125 column minus 1 below 125 kHz, then -1 at 4
/// symbols and -2 at 8 or more (ZephCore `sx126x_cad_detect_peak`).
pub fn cad_det_peak(sf: u8, bw_hz: u32, symbols: u8) -> u8 {
    const BW500: [u8; 8] = [22, 23, 25, 26, 30, 31, 33, 35];
    const BW125: [u8; 8] = [20, 21, 22, 24, 24, 25, 27, 27];
    let i = usize::from(sf.clamp(5, 12) - 5);
    let base = if bw_hz >= 500_000 {
        BW500[i]
    } else if bw_hz >= 125_000 {
        BW125[i]
    } else {
        BW125[i] - 1
    };
    let correction = match symbols {
        s if s >= 8 => 2,
        s if s >= 4 => 1,
        _ => 0,
    };
    base - correction
}

/// One PaConfig + SetTxParams setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PaSetting {
    /// paDutyCycle.
    pub duty_cycle: u8,
    /// hpMax.
    pub hp_max: u8,
    /// deviceSel.
    pub device_sel: u8,
    /// SetTxParams power byte (not necessarily the requested dBm).
    pub power: i8,
    /// OCP register value.
    pub ocp: u8,
}

/// Lowest and highest programmable power for a chip, in dBm.
pub fn power_range(kind: LoraChipKind) -> (i8, i8) {
    match kind {
        LoraChipKind::Sx1261 => (-17, 14),
        _ => (-9, 22),
    }
}

/// PA setting for a requested power, clamped to the chip's range.
///
/// High-power PA (SX1262/SX1268): RadioLib PR #1662's measured-optimal table
/// as ZephCore uses it, index = power + 9; the power byte is sent verbatim.
/// SX1261: the datasheet's +14 dBm configuration.
pub fn pa_setting(kind: LoraChipKind, dbm: i8) -> PaSetting {
    // (paDutyCycle, hpMax, SetTxParams power) for -9..=+22 dBm.
    const HP: [(u8, u8, i8); 32] = [
        (2, 2, -5),
        (2, 1, 0),
        (1, 1, 3),
        (1, 2, 0),
        (1, 1, 6),
        (1, 2, 3),
        (2, 2, 2),
        (4, 1, 6),
        (1, 1, 11),
        (2, 1, 11),
        (1, 1, 14),
        (2, 1, 14),
        (1, 1, 20),
        (1, 1, 22),
        (2, 2, 11),
        (3, 1, 21),
        (1, 2, 17),
        (4, 2, 13),
        (1, 2, 20),
        (1, 2, 22),
        (2, 2, 21),
        (3, 2, 21),
        (1, 4, 19),
        (1, 4, 20),
        (3, 3, 20),
        (2, 5, 19),
        (1, 6, 22),
        (2, 5, 22),
        (3, 5, 22),
        (3, 6, 22),
        (4, 6, 22),
        (4, 7, 22),
    ];
    let (lo, hi) = power_range(kind);
    let req = dbm.clamp(lo, hi);
    match kind {
        LoraChipKind::Sx1261 => PaSetting {
            duty_cycle: 0x04,
            hp_max: 0x00,
            device_sel: DEVICE_SEL_SX1261,
            power: req,
            ocp: OCP_SX1261,
        },
        _ => {
            let (duty_cycle, hp_max, power) = HP[(req - lo) as usize];
            PaSetting {
                duty_cycle,
                hp_max,
                device_sel: DEVICE_SEL_SX1262,
                power,
                ocp: OCP_SX1262,
            }
        }
    }
}

/// PA setting for a requested power on a board with the given [`PaMode`].
///
/// [`PaMode::Table`] is [`pa_setting`]. [`PaMode::External`] (SX1262/SX1268 only; an
/// SX1261 keeps its own configuration) is RadioLib's classic setting: paDutyCycle 0x04,
/// hpMax 0x07, deviceSel SX1262, OCP 140 mA, and the power byte equal to the requested
/// dBm, clamped to the chip range and to `max_dbm`. An external PA wants a drive level that
/// steps evenly with the setting; the table changes duty cycle and hpMax with every step,
/// which was tuned for a bare chip into 50 ohm.
///
/// Without the `external-pa` feature every mode gets the table.
pub fn pa_setting_for(kind: LoraChipKind, dbm: i8, mode: PaMode, max_dbm: i8) -> PaSetting {
    #[cfg(not(feature = "external-pa"))]
    let _ = (mode, max_dbm);
    match (mode, kind) {
        // Compiled only with `external-pa`, so the other boards' images carry none of it.
        #[cfg(feature = "external-pa")]
        (PaMode::External, LoraChipKind::Sx1262 | LoraChipKind::Sx1268) => {
            let (lo, hi) = power_range(kind);
            PaSetting {
                duty_cycle: 0x04,
                hp_max: 0x07,
                device_sel: DEVICE_SEL_SX1262,
                power: dbm.clamp(lo, hi.min(max_dbm)),
                ocp: OCP_SX1262,
            }
        }
        _ => pa_setting(kind, dbm),
    }
}

/// RSSI/AGC band calibration (DS §6.1.6, Table 6-4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AgcBandCal {
    /// 0x089C bits 4:0.
    pub rssi_meas_cal_h: u8,
    /// 0x089D.
    pub rssi_meas_cal_l: u8,
    /// 0x08B9.
    pub gforst_powthr: u8,
    /// AgcSensiAdjust, 0x08AC bits 7:2.
    pub sensi_adjust: u8,
    /// 0x08F5..=0x08FB.
    pub gain_tune: [u8; 7],
}

/// Band calibration for a frequency: the 470-490 MHz column below 600 MHz,
/// else the 868-915 MHz column the chip ships with.
pub fn agc_band_cal(freq_hz: u32) -> AgcBandCal {
    if freq_hz < 600_000_000 {
        AgcBandCal {
            rssi_meas_cal_h: 0x01,
            rssi_meas_cal_l: 0x27,
            gforst_powthr: 0x04,
            sensi_adjust: 0x22,
            gain_tune: [0xDE, 0xE2, 0x32, 0x44, 0x33, 0x34, 0x04],
        }
    } else {
        AgcBandCal {
            rssi_meas_cal_h: 0x01,
            rssi_meas_cal_l: 0x53,
            gforst_powthr: 0x0A,
            sensi_adjust: 0x25,
            gain_tune: [0; 7],
        }
    }
}

/// 0x08AC value: AgcSensiAdjust in bits 7:2, gain mode in bits 1:0.
pub fn rx_gain_byte(sensi_adjust: u8, boosted: bool) -> u8 {
    (sensi_adjust << 2) | if boosted { RX_GAIN_BOOST_BITS } else { 0 }
}

const IRQ_MAP: [(u16, Irq); 10] = [
    (IRQ_TX_DONE, Irq::TX_DONE),
    (IRQ_RX_DONE, Irq::RX_DONE),
    (IRQ_PREAMBLE_DETECTED, Irq::PREAMBLE_DETECTED),
    (IRQ_SYNC_WORD_VALID, Irq::SYNC_WORD_VALID),
    (IRQ_HEADER_VALID, Irq::HEADER_VALID),
    (IRQ_HEADER_ERR, Irq::HEADER_ERR),
    (IRQ_CRC_ERR, Irq::CRC_ERR),
    (IRQ_CAD_DONE, Irq::CAD_DONE),
    (IRQ_CAD_DETECTED, Irq::CAD_DETECTED),
    (IRQ_TIMEOUT, Irq::TIMEOUT),
];

/// Chip IRQ register value to [`Irq`].
pub fn irq_from_raw(raw: u16) -> Irq {
    IRQ_MAP
        .iter()
        .filter(|(bit, _)| raw & bit != 0)
        .fold(Irq::empty(), |acc, &(_, f)| acc | f)
}

/// [`Irq`] to the chip IRQ register value.
pub fn irq_to_raw(irq: Irq) -> u16 {
    IRQ_MAP
        .iter()
        .filter(|(_, f)| irq.contains(*f))
        .fold(0, |acc, &(bit, _)| acc | bit)
}

/// Whether the 16-byte version string identifies an SX126x-family chip
/// (all members report "SX1261 ..." or "SX126x ..."; RadioLib's check).
pub fn is_sx126x_version(s: &[u8]) -> bool {
    s.windows(5).any(|w| w == b"SX126")
}

/// Hardware version from the version string: the trailing four hex digits
/// ("SX1261 V2D 2D02" -> 0x2D02), or 0 when they are not hex.
pub fn version_from_string(s: &[u8]) -> u16 {
    let text = s.split(|&b| b == 0).next().unwrap_or(&[]);
    let text = text.trim_ascii_end();
    if text.len() < 4 {
        return 0;
    }
    let tail = &text[text.len() - 4..];
    tail.iter()
        .try_fold(0u16, |acc, &b| {
            let d = (b as char).to_digit(16)?;
            Some((acc << 4) | d as u16)
        })
        .unwrap_or(0)
}

/// Chip mode field (bits 6:4) of a GetStatus byte.
pub fn status_chip_mode(status: u8) -> u8 {
    (status >> 4) & 0x07
}

/// Whether a chip mode is one the datasheet defines (STBY_RC .. TX).
pub fn is_valid_chip_mode(mode: u8) -> bool {
    (2..=6).contains(&mode)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bandwidth_codes() {
        assert_eq!(bw_code(62_500), Some(0x03));
        assert_eq!(bw_code(125_000), Some(0x04));
        assert_eq!(bw_code(500_000), Some(0x06));
        assert_eq!(bw_code(7_812), Some(0x00));
        assert_eq!(bw_code(62_000), None);
        assert_eq!(bw_code(0), None);
    }

    #[test]
    fn tcxo_codes() {
        assert_eq!(tcxo_voltage_code(1800), Some(0x02));
        assert_eq!(tcxo_voltage_code(3300), Some(0x07));
        assert_eq!(tcxo_voltage_code(1750), None);
    }

    #[test]
    fn image_cal_bands() {
        assert_eq!(image_cal_band(869_618_000), [0xD7, 0xDB]);
        assert_eq!(image_cal_band(915_000_000), [0xE1, 0xE9]);
        assert_eq!(image_cal_band(433_000_000), [0x6B, 0x6F]);
        assert_eq!(image_cal_band(490_000_000), [0x75, 0x81]);
        assert_eq!(image_cal_band(780_000_000), [0xC1, 0xC5]);
    }

    #[test]
    fn rf_frequency_word() {
        // 869.618 MHz * 2^25 / 32e6 = 911_860_563.9 -> floor.
        assert_eq!(rf_freq_word(869_618_000), 911_860_563);
        assert_eq!(rf_freq_word(915_000_000), 959_447_040);
        assert_eq!(rf_freq_word(960_000_000), 1_006_632_960);
    }

    #[test]
    fn sync_words() {
        assert_eq!(sync_word_regs(0x12), [0x14, 0x24]);
        assert_eq!(sync_word_regs(0x34), [0x34, 0x44]);
    }

    #[test]
    fn cad_codes_and_peaks() {
        assert_eq!(cad_symbols_code(4), Some(0x02));
        assert_eq!(cad_symbols_code(16), Some(0x04));
        assert_eq!(cad_symbols_code(3), None);
        // SF8/BW62.5/4 symbols: 24 - 1 - 1.
        assert_eq!(cad_det_peak(8, 62_500, 4), 22);
        // ZephCore: sub-125 row reproduces SF+13 at SF7 with 2 symbols.
        assert_eq!(cad_det_peak(7, 62_500, 2), 21);
        assert_eq!(cad_det_peak(12, 500_000, 4), 34);
        assert_eq!(cad_det_peak(9, 250_000, 8), 22);
        // Out-of-range SF clamps.
        assert_eq!(cad_det_peak(3, 125_000, 1), 20);
        assert_eq!(cad_det_peak(14, 125_000, 1), 27);
        for sf in 5..=12 {
            for bw in [7_812, 62_500, 125_000, 500_000] {
                for s in [1, 2, 4, 8, 16] {
                    let p = cad_det_peak(sf, bw, s);
                    assert!((CAD_PEAK_MIN..=CAD_PEAK_MAX).contains(&p));
                }
            }
        }
    }

    #[test]
    fn pa_table() {
        let top = pa_setting(LoraChipKind::Sx1262, 22);
        assert_eq!((top.duty_cycle, top.hp_max, top.power), (4, 7, 22));
        assert_eq!(top.ocp, OCP_SX1262);
        assert_eq!(top.device_sel, DEVICE_SEL_SX1262);
        let low = pa_setting(LoraChipKind::Sx1262, -9);
        assert_eq!((low.duty_cycle, low.hp_max, low.power), (2, 2, -5));
        // Clamped at both ends.
        assert_eq!(pa_setting(LoraChipKind::Sx1262, 30), top);
        assert_eq!(pa_setting(LoraChipKind::Sx1262, -40), low);
        assert_eq!(pa_setting(LoraChipKind::Sx1268, 22), top);
        let s61 = pa_setting(LoraChipKind::Sx1261, 20);
        assert_eq!(s61.power, 14);
        assert_eq!(s61.device_sel, DEVICE_SEL_SX1261);
        assert_eq!(s61.ocp, OCP_SX1261);
        assert_eq!(power_range(LoraChipKind::Sx1261), (-17, 14));
    }

    #[cfg(feature = "external-pa")]
    #[test]
    fn pa_external_mode() {
        for dbm in -9..=22 {
            let pa = pa_setting_for(LoraChipKind::Sx1262, dbm, PaMode::External, 22);
            assert_eq!((pa.duty_cycle, pa.hp_max), (4, 7));
            assert_eq!(pa.device_sel, DEVICE_SEL_SX1262);
            assert_eq!(pa.ocp, OCP_SX1262);
            assert_eq!(pa.power, dbm);
        }
        let pa = |d| pa_setting_for(LoraChipKind::Sx1262, d, PaMode::External, 22);
        assert_eq!(pa(30).power, 22);
        assert_eq!(pa(-40).power, -9);
        // The board's cap applies.
        let capped = pa_setting_for(LoraChipKind::Sx1262, 22, PaMode::External, 20);
        assert_eq!(capped.power, 20);
        // The B&Q Station G2's PA is damaged above 19 dBm.
        for dbm in [19, 20, 22, i8::MAX] {
            let pa = pa_setting_for(LoraChipKind::Sx1262, dbm, PaMode::External, 19);
            assert_eq!(pa.power, 19);
        }
        // An SX1261 keeps its own setting.
        assert_eq!(
            pa_setting_for(LoraChipKind::Sx1261, 20, PaMode::External, 22),
            pa_setting(LoraChipKind::Sx1261, 20)
        );
    }

    #[test]
    fn pa_table_mode_is_unchanged() {
        for kind in [
            LoraChipKind::Sx1261,
            LoraChipKind::Sx1262,
            LoraChipKind::Sx1268,
        ] {
            for dbm in -20..=30 {
                assert_eq!(
                    pa_setting_for(kind, dbm, PaMode::Table, 22),
                    pa_setting(kind, dbm)
                );
            }
        }
        assert_eq!(PaMode::default(), PaMode::Table);
    }

    #[test]
    fn agc_band() {
        assert_eq!(agc_band_cal(869_618_000).sensi_adjust, 0x25);
        assert_eq!(agc_band_cal(433_000_000).sensi_adjust, 0x22);
        assert_eq!(rx_gain_byte(0x25, true), 0x96);
        assert_eq!(rx_gain_byte(0x25, false), 0x94);
    }

    #[test]
    fn irq_mapping_round_trips() {
        for (bit, flag) in IRQ_MAP {
            assert_eq!(irq_from_raw(bit), flag);
            assert_eq!(irq_to_raw(flag), bit);
        }
        assert_eq!(irq_from_raw(IRQ_ALL), Irq::all());
        assert_eq!(irq_to_raw(Irq::all()), IRQ_ALL);
        // Reserved bits are ignored.
        assert_eq!(irq_from_raw(0xFC00), Irq::empty());
    }

    #[test]
    fn version_strings() {
        assert!(is_sx126x_version(b"SX1261 V2D 2D02\0"));
        assert!(!is_sx126x_version(&[0u8; 16]));
        assert!(!is_sx126x_version(&[0xFFu8; 16]));
        assert!(!is_sx126x_version(b"LR1110"));
        assert_eq!(version_from_string(b"SX1261 V2D 2D02\0"), 0x2D02);
        assert_eq!(version_from_string(b"SX1261 V2D 2D0Z\0"), 0);
        assert_eq!(version_from_string(b"SX1\0"), 0);
        assert_eq!(version_from_string(b""), 0);
    }

    #[test]
    fn chip_modes() {
        assert_eq!(status_chip_mode(0x22), 2);
        assert!(is_valid_chip_mode(2));
        assert!(is_valid_chip_mode(6));
        assert!(!is_valid_chip_mode(0));
        assert!(!is_valid_chip_mode(7));
    }
}
