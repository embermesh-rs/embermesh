//! LR2021 lookup tables and pure argument encoders, ported from ZephCore's
//! `lr20xx_lora.c` and Semtech's lr20xx_driver.

use super::regs::*;
use crate::timing::ldro_enabled;
use crate::types::{Irq, ModemConfig};

/// Bandwidths the LR2021 LoRa modem accepts, in Hz, with their
/// SetLoraModulationParams codes. The wide set (203..1000 kHz) is the
/// 2.4 GHz family; 203/406/812 are the chip's true values.
pub const BANDWIDTHS: [(u32, u8); 10] = [
    (31_250, 0x02),
    (41_667, 0x0A),
    (62_500, 0x03),
    (125_000, 0x04),
    (203_000, 0x0D),
    (250_000, 0x05),
    (406_000, 0x0E),
    (500_000, 0x06),
    (812_000, 0x0F),
    (1_000_000, 0x07),
];

/// Sub-GHz (LF) carrier range, in Hz.
pub const FREQ_RANGE_LF_HZ: core::ops::RangeInclusive<u32> = 150_000_000..=960_000_000;
/// 2.4 GHz (HF) carrier range, in Hz.
pub const FREQ_RANGE_HF_HZ: core::ops::RangeInclusive<u32> = 1_900_000_000..=2_500_000_000;

/// LF/HF split, Semtech's (`ral_lr20xx_bsp.c`): in the dead zone between the
/// two paths.
const HF_THRESHOLD_HZ: u32 = 1_500_000_000;

/// Lowest and highest TX power on the LF PA, dBm.
pub const LF_POWER_DBM: (i8, i8) = (-10, 22);
/// Lowest and highest TX power on the HF PA, dBm.
pub const HF_POWER_DBM: (i8, i8) = (-17, 12);

/// Lowest detPeak the adaptive CAD may program (three below DS Table 6-19's
/// lowest cell).
pub const CAD_PEAK_MIN: u8 = 48;
/// Highest detPeak the adaptive CAD may program.
pub const CAD_PEAK_MAX: u8 = 90;
/// CAD symbols ZephCore programs.
pub const DEFAULT_CAD_SYMBOLS: u8 = 4;

/// Whether `freq_hz` is on the 2.4 GHz (HF) path.
pub fn is_hf(freq_hz: u32) -> bool {
    freq_hz >= HF_THRESHOLD_HZ
}

/// SetRxPath path argument for a frequency.
pub fn rx_path(freq_hz: u32) -> u8 {
    if is_hf(freq_hz) {
        RX_PATH_HF
    } else {
        RX_PATH_LF
    }
}

/// SetLoraModulationParams bandwidth code, if supported.
pub fn bw_code(bw_hz: u32) -> Option<u8> {
    BANDWIDTHS
        .iter()
        .find(|(hz, _)| *hz == bw_hz)
        .map(|&(_, code)| code)
}

/// TX power range for the band `freq_hz` is on.
pub fn power_range(freq_hz: u32) -> (i8, i8) {
    if is_hf(freq_hz) {
        HF_POWER_DBM
    } else {
        LF_POWER_DBM
    }
}

/// SetTcxoMode voltage code (DS Table 6-65): the highest step not above
/// `mv`, 1.6 V below that (ZephCore `get_tcxo_voltage`).
pub fn tcxo_voltage_code(mv: u16) -> u8 {
    match mv {
        3300.. => 0x07,
        3000.. => 0x06,
        2700.. => 0x05,
        2400.. => 0x04,
        2200.. => 0x03,
        1800.. => 0x02,
        1700.. => 0x01,
        _ => 0x00,
    }
}

/// SetTcxoMode start time: 32 MHz clock periods (DS §6.11.3), not RTC
/// ticks. Saturates.
pub fn tcxo_start_periods(startup_us: u32) -> u32 {
    startup_us.saturating_mul(32)
}

/// SetPaConfig and SetTxParams for one power level.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PaSetting {
    /// SetPaConfig arguments.
    pub pa_cfg: [u8; 3],
    /// SetTxParams power, half-dBm.
    pub half_power: i8,
}

/// Semtech `LR20XX_PA_LF_CFG_TABLE`, -10..=+22 dBm: (half-dBm power,
/// pa_lf_duty_cycle, pa_lf_slices). A matched triple per level.
const PA_LF: [(i8, u8, u8); 33] = [
    (-18, 3, 6),
    (-13, 2, 5),
    (-13, 6, 1),
    (-6, 6, 0),
    (4, 1, 0),
    (4, 2, 0),
    (2, 1, 3),
    (14, 0, 0),
    (9, 0, 3),
    (11, 3, 0),
    (16, 1, 0),
    (11, 7, 0),
    (18, 2, 0),
    (16, 5, 0),
    (17, 7, 0),
    (21, 1, 2),
    (25, 3, 0),
    (32, 0, 1),
    (32, 2, 0),
    (27, 3, 1),
    (32, 2, 1),
    (28, 5, 1),
    (30, 5, 1),
    (34, 4, 1),
    (31, 5, 4),
    (34, 4, 4),
    (34, 5, 6),
    (39, 3, 5),
    (37, 6, 6),
    (40, 5, 5),
    (41, 7, 4),
    (43, 7, 4),
    (44, 7, 7),
];

/// Semtech `LR20XX_PA_HF_CFG_TABLE`, -17..=+12 dBm: (half-dBm power,
/// pa_hf_duty_cycle, pa_lf_slices = the LF PA's unused default 7).
const PA_HF: [(i8, u8, u8); 30] = [
    (-39, 29, 7),
    (-39, 16, 7),
    (-35, 19, 7),
    (-32, 19, 7),
    (-29, 19, 7),
    (-27, 16, 7),
    (-24, 17, 7),
    (-22, 16, 7),
    (-19, 18, 7),
    (-17, 16, 7),
    (-14, 21, 7),
    (-12, 18, 7),
    (-7, 30, 7),
    (-8, 16, 7),
    (-5, 24, 7),
    (-2, 27, 7),
    (1, 29, 7),
    (4, 30, 7),
    (6, 30, 7),
    (7, 28, 7),
    (8, 25, 7),
    (10, 25, 7),
    (15, 31, 7),
    (16, 30, 7),
    (18, 30, 7),
    (21, 31, 7),
    (22, 30, 7),
    (24, 30, 7),
    (24, 26, 7),
    (24, 16, 7),
];

/// DS §7.4.1: HF PA duty cycle when the HF PA is unused.
const PA_HF_DUTY_UNUSED: u8 = 16;
/// LF PA duty cycle when the LF PA is unused.
const PA_LF_DUTY_UNUSED: u8 = 6;

/// PA configuration for `dbm` on `freq_hz`'s band, clamped to that band's
/// table (ZephCore `lr20xx_get_pa_cfg_for_power`). PA LF mode is FSM (0).
pub fn pa_setting(dbm: i8, freq_hz: u32) -> PaSetting {
    let (lo, hi) = power_range(freq_hz);
    let idx = usize::from(dbm.clamp(lo, hi).abs_diff(lo));
    if is_hf(freq_hz) {
        let (half_power, hf_duty, lf_slices) = PA_HF[idx];
        PaSetting {
            pa_cfg: [1 << 7, (PA_LF_DUTY_UNUSED << 4) | lf_slices, hf_duty],
            half_power,
        }
    } else {
        let (half_power, lf_duty, lf_slices) = PA_LF[idx];
        PaSetting {
            pa_cfg: [0, (lf_duty << 4) | lf_slices, PA_HF_DUTY_UNUSED],
            half_power,
        }
    }
}

/// DS Table 6-19 detPeak: rows CAD symbols 1..=4, columns SF5..=SF12.
const CAD_PEAK: [[u8; 8]; 4] = [
    [60, 60, 60, 64, 64, 66, 70, 74],
    [56, 56, 56, 58, 58, 60, 64, 68],
    [51, 51, 52, 54, 56, 60, 60, 65],
    [51, 51, 51, 54, 56, 60, 60, 64],
];

/// Base CAD detPeak for an SF and symbol count (ZephCore
/// `lr20xx_cad_detect_peak`): SF outside 5..=12 reads as SF9, counts above
/// 4 use the 4-symbol row.
pub fn cad_det_peak(sf: u8, symbols: u8) -> u8 {
    let sf = if (5..=12).contains(&sf) { sf } else { 9 };
    let row = usize::from(symbols.clamp(1, 4) - 1);
    CAD_PEAK[row][usize::from(sf - 5)]
}

/// CalibFE arguments for `freq_hz`: both 4 MHz grid neighbours, nearest
/// first, then an unused slot; bit 15 selects the HF path
/// (ZephCore `lr20xx_calibrate_front_end`).
pub fn front_end_cal_args(freq_hz: u32) -> [u8; 6] {
    const STEP: u64 = 4_000_000;
    let f = u64::from(freq_hz);
    let lo = f / STEP * STEP;
    let hi = f.div_ceil(STEP) * STEP;
    let (first, second) = if lo == hi {
        (lo, 0)
    } else if f - lo <= hi - f {
        (lo, hi)
    } else {
        (hi, lo)
    };
    let hf = if is_hf(freq_hz) { 0x8000 } else { 0 };
    // ceil(x / 4 MHz) fits 16 bits for any u32 frequency.
    let raw = |x: u64| (hf | x.div_ceil(STEP) as u16).to_be_bytes();
    let [a, b] = raw(first);
    let [c, d] = raw(second);
    let [e, g] = raw(0);
    [a, b, c, d, e, g]
}

/// SetLoraModulationParams arguments (SF/BW, CR/PPM). PPM 1/4 is the LDRO
/// equivalent, on for symbols over 16.38 ms.
pub fn modulation_args(cfg: &ModemConfig, bw: u8) -> [u8; 2] {
    let ppm = u8::from(ldro_enabled(cfg.sf, cfg.bw_hz));
    [(cfg.sf << 4) | bw, ((cfg.cr - 4) << 4) | ppm]
}

/// SetLoraPacketParams arguments: preamble, payload length, explicit
/// header, CRC on, standard IQ.
pub fn packet_args(preamble: u16, len: u8) -> [u8; 4] {
    let [p_hi, p_lo] = preamble.to_be_bytes();
    [p_hi, p_lo, len, PKT_EXPLICIT_CRC_STD_IQ]
}

/// Time on air as ZephCore's LR20xx driver computes it
/// (`lr20xx_lora_airtime`): no SF5/SF6 sync-symbol term, CRC always
/// counted. Integer form of the f32 expression; truncates to whole ms.
pub fn airtime_ms(cfg: &ModemConfig, len: usize) -> u32 {
    if cfg.bw_hz == 0 || !(5..=12).contains(&cfg.sf) {
        return 0;
    }
    let sf = i64::from(cfg.sf);
    let de = i64::from(ldro_enabled(cfg.sf, cfg.bw_hz));
    let len = i64::try_from(len)
        .unwrap_or(i64::MAX / 16)
        .min(i64::MAX / 16);
    let num = 8 * len - 4 * sf + 28 + 16;
    let den = 4 * (sf - 2 * de);
    let blocks = if num > 0 { (num + den - 1) / den } else { 0 };
    let payload_sym = 8 + blocks * i64::from(cfg.cr);
    // Quarter symbols keep the 4.25-symbol term exact.
    let total_q = i64::from(cfg.preamble_len) * 4 + 17 + 4 * payload_sym;
    let total_q = u128::try_from(total_q).unwrap_or(0);
    let ms = (total_q << cfg.sf) * 1000 / (4 * u128::from(cfg.bw_hz));
    u32::try_from(ms).unwrap_or(u32::MAX)
}

/// Floor of the chip TX safeguard, ms.
pub const TX_TIMEOUT_FLOOR_MS: u32 = 5000;

/// SetTx timeout in RTC steps for a `len`-byte frame: airtime +25% +500 ms,
/// at least 5 s, saturated at 24 bits.
pub fn tx_timeout_steps(cfg: &ModemConfig, len: usize) -> u32 {
    let air = airtime_ms(cfg, len);
    let ms = air
        .saturating_add(air / 4)
        .saturating_add(500)
        .max(TX_TIMEOUT_FLOOR_MS);
    ms_to_rtc_steps24(ms)
}

/// Milliseconds to 32.768 kHz RTC steps, saturated at 24 bits
/// (`zc_lora_ms_to_steps24`).
pub fn ms_to_rtc_steps24(ms: u32) -> u32 {
    (u64::from(ms) * u64::from(RTC_HZ) / 1000).min(0x00FF_FFFF) as u32
}

const IRQ_MAP: [(u32, Irq); 9] = [
    (IRQ_TX_DONE, Irq::TX_DONE),
    (IRQ_RX_DONE, Irq::RX_DONE),
    (IRQ_PREAMBLE_DETECTED, Irq::PREAMBLE_DETECTED),
    (IRQ_SYNC_WORD_HEADER_VALID, Irq::HEADER_VALID),
    (IRQ_LORA_HEADER_ERROR, Irq::HEADER_ERR),
    (IRQ_CRC_ERROR, Irq::CRC_ERR),
    (IRQ_CAD_DONE, Irq::CAD_DONE),
    (IRQ_CAD_DETECTED, Irq::CAD_DETECTED),
    (IRQ_TIMEOUT, Irq::TIMEOUT),
];

/// Chip IRQ word to [`Irq`]. The chip's combined sync-word/header-valid bit
/// reads as `HEADER_VALID` (in LoRa it means a valid header).
pub fn irq_from_raw(raw: u32) -> Irq {
    IRQ_MAP
        .iter()
        .filter(|(bit, _)| raw & bit != 0)
        .fold(Irq::empty(), |acc, &(_, f)| acc | f)
}

/// [`Irq`] to the chip IRQ word. `SYNC_WORD_VALID` shares the
/// header-valid bit.
pub fn irq_to_raw(irq: Irq) -> u32 {
    let sync = if irq.contains(Irq::SYNC_WORD_VALID) {
        IRQ_SYNC_WORD_HEADER_VALID
    } else {
        0
    };
    IRQ_MAP
        .iter()
        .filter(|(_, f)| irq.contains(*f))
        .fold(sync, |acc, &(bit, _)| acc | bit)
}

/// Command status field of a stat1 byte (bits 2:1).
pub fn cmd_status(stat1: u8) -> u8 {
    (stat1 >> 1) & 0x03
}

/// Chip mode field of a stat2 byte (bits 2:0).
pub fn chip_mode(stat2: u8) -> u8 {
    stat2 & 0x07
}

/// Whether a stat2 byte names a reset as the last start of the chip (bits 7:4). A wake from sleep
/// is none.
pub fn was_reset(stat2: u8) -> bool {
    matches!(stat2 >> 4, RESET_POWER | RESET_PIN)
}

/// The 24-bit signed frequency offset at the end of GetLoraPacketStatus.
pub fn freq_offset_hz(b: [u8; 3]) -> i32 {
    (i32::from_be_bytes([b[0], b[1], b[2], 0])) >> 8
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(sf: u8, bw_hz: u32, cr: u8, preamble_len: u16) -> ModemConfig {
        ModemConfig {
            freq_hz: 869_618_000,
            bw_hz,
            sf,
            cr,
            tx_power_dbm: 22,
            sync_word: 0x12,
            preamble_len,
        }
    }

    #[test]
    fn pa_table_ends_and_clamp() {
        let lf = 869_618_000;
        assert_eq!(
            pa_setting(22, lf),
            PaSetting {
                pa_cfg: [0x00, 0x77, 16],
                half_power: 44
            }
        );
        assert_eq!(pa_setting(-10, lf).half_power, -18);
        assert_eq!(pa_setting(-10, lf).pa_cfg, [0x00, 0x36, 16]);
        assert_eq!(pa_setting(0, lf).half_power, 16);
        // Clamped to the band.
        assert_eq!(pa_setting(30, lf), pa_setting(22, lf));
        assert_eq!(pa_setting(-128, lf), pa_setting(-10, lf));
        let hf = 2_445_000_000;
        assert_eq!(
            pa_setting(12, hf),
            PaSetting {
                pa_cfg: [0x80, 0x67, 16],
                half_power: 24
            }
        );
        assert_eq!(pa_setting(-17, hf).pa_cfg, [0x80, 0x67, 29]);
        assert_eq!(pa_setting(22, hf), pa_setting(12, hf));
    }

    #[test]
    fn cad_peak_table() {
        assert_eq!(cad_det_peak(8, 4), 54);
        assert_eq!(cad_det_peak(5, 1), 60);
        assert_eq!(cad_det_peak(12, 4), 64);
        assert_eq!(cad_det_peak(12, 16), 64);
        assert_eq!(cad_det_peak(7, 0), 60);
        assert_eq!(cad_det_peak(4, 4), 56);
        assert_eq!(cad_det_peak(13, 2), 58);
    }

    #[test]
    fn front_end_cal_points() {
        // 869.618 MHz: 868 (217) nearer than 872 (218).
        assert_eq!(
            front_end_cal_args(869_618_000),
            [0x00, 0xD9, 0x00, 0xDA, 0x00, 0x00]
        );
        // 871 MHz: 872 nearer.
        assert_eq!(
            front_end_cal_args(871_000_000),
            [0x00, 0xDA, 0x00, 0xD9, 0x00, 0x00]
        );
        // Midpoint ties to the lower neighbour.
        assert_eq!(
            front_end_cal_args(870_000_000),
            [0x00, 0xD9, 0x00, 0xDA, 0x00, 0x00]
        );
        // On the grid: one point.
        assert_eq!(
            front_end_cal_args(868_000_000),
            [0x00, 0xD9, 0x00, 0x00, 0x00, 0x00]
        );
        // HF sets bit 15 in every slot, the unused ones included.
        assert_eq!(
            front_end_cal_args(2_440_000_000),
            [0x82, 0x62, 0x80, 0x00, 0x80, 0x00]
        );
        // Extreme input does not overflow.
        let _ = front_end_cal_args(u32::MAX);
    }

    #[test]
    fn tcxo_codes_and_periods() {
        assert_eq!(tcxo_voltage_code(1600), 0x00);
        assert_eq!(tcxo_voltage_code(0), 0x00);
        assert_eq!(tcxo_voltage_code(1700), 0x01);
        assert_eq!(tcxo_voltage_code(1799), 0x01);
        assert_eq!(tcxo_voltage_code(1800), 0x02);
        assert_eq!(tcxo_voltage_code(2200), 0x03);
        assert_eq!(tcxo_voltage_code(2400), 0x04);
        assert_eq!(tcxo_voltage_code(2700), 0x05);
        assert_eq!(tcxo_voltage_code(3000), 0x06);
        assert_eq!(tcxo_voltage_code(3300), 0x07);
        assert_eq!(tcxo_voltage_code(u16::MAX), 0x07);
        assert_eq!(tcxo_start_periods(5000), 160_000);
        assert_eq!(tcxo_start_periods(u32::MAX), u32::MAX);
    }

    #[test]
    fn bandwidth_codes() {
        assert_eq!(bw_code(62_500), Some(0x03));
        assert_eq!(bw_code(812_000), Some(0x0F));
        assert_eq!(bw_code(7_812), None);
        assert_eq!(bw_code(62_000), None);
    }

    #[test]
    fn modulation_and_packet_bytes() {
        assert_eq!(modulation_args(&cfg(8, 62_500, 5, 32), 0x03), [0x83, 0x10]);
        // SF12/BW125: LDRO (PPM 1/4) on, CR 4/8.
        assert_eq!(
            modulation_args(&cfg(12, 125_000, 8, 16), 0x04),
            [0xC4, 0x41]
        );
        assert_eq!(packet_args(32, 0xFF), [0x00, 0x20, 0xFF, 0x02]);
        assert_eq!(packet_args(0x1234, 7), [0x12, 0x34, 7, 0x02]);
    }

    /// `lr20xx_lora_airtime`, transcribed in f32.
    fn zephcore_airtime(c: &ModemConfig, len: u32) -> u32 {
        let sf = f32::from(c.sf);
        let bw = c.bw_hz as f32;
        let cr = f32::from(c.cr);
        let ts = (1u32 << c.sf) as f32 / bw;
        let de = if ldro_enabled(c.sf, c.bw_hz) {
            1.0
        } else {
            0.0
        };
        let x = (8.0 * len as f32 - 4.0 * sf + 28.0 + 16.0) / (4.0 * (sf - 2.0 * de));
        // ceil without std: x is small, so the truncation trick is exact.
        let c_x = {
            let t = x as i32 as f32;
            if t < x { t + 1.0 } else { t }
        };
        let n_payload = 8.0 + (c_x * cr).max(0.0);
        let t_pre = (f32::from(c.preamble_len) + 4.25) * ts;
        ((t_pre + n_payload * ts) * 1000.0) as u32
    }

    #[test]
    fn airtime_matches_zephcore_lr_formula() {
        for &(sf, bw) in &[
            (7, 62_500),
            (8, 62_500),
            (10, 250_000),
            (12, 125_000),
            (5, 500_000),
        ] {
            for cr in 5..=8 {
                for len in [0u32, 1, 10, 50, 100, 255] {
                    let c = cfg(sf, bw, cr, 16);
                    let a = airtime_ms(&c, len as usize);
                    let z = zephcore_airtime(&c, len);
                    assert!(
                        a.abs_diff(z) <= 1,
                        "sf{sf} bw{bw} cr{cr} len{len}: {a} vs {z}"
                    );
                }
            }
        }
        assert_eq!(airtime_ms(&cfg(8, 0, 5, 16), 10), 0);
        assert_eq!(airtime_ms(&cfg(4, 125_000, 5, 16), 10), 0);
        let _ = airtime_ms(&cfg(12, 31_250, 8, u16::MAX), usize::MAX);
    }

    #[test]
    fn tx_timeout_floor_and_saturation() {
        // Short frames hit the 5 s floor: 5000 ms = 163 840 steps.
        assert_eq!(tx_timeout_steps(&cfg(8, 62_500, 5, 32), 5), 163_840);
        assert_eq!(ms_to_rtc_steps24(1000), 32_768);
        assert_eq!(ms_to_rtc_steps24(u32::MAX), 0x00FF_FFFF);
        // SF12/BW31.25 255 bytes exceeds 5 s.
        let slow = cfg(12, 31_250, 8, 16);
        let air = airtime_ms(&slow, 255);
        assert_eq!(
            tx_timeout_steps(&slow, 255),
            ms_to_rtc_steps24(air + air / 4 + 500)
        );
    }

    #[test]
    fn irq_mapping_round_trip() {
        assert_eq!(
            irq_from_raw(IRQ_ALL | (1 << 11)),
            Irq::all() - Irq::SYNC_WORD_VALID
        );
        assert_eq!(irq_from_raw(IRQ_ERROR | IRQ_CMD_ERROR), Irq::empty());
        assert_eq!(irq_from_raw(IRQ_SYNC_WORD_HEADER_VALID), Irq::HEADER_VALID);
        assert_eq!(irq_to_raw(Irq::SYNC_WORD_VALID), IRQ_SYNC_WORD_HEADER_VALID);
        assert_eq!(irq_to_raw(Irq::RX_PROGRESS), 0x0000_0260);
        for (bit, f) in IRQ_MAP {
            assert_eq!(irq_to_raw(f), bit);
            assert_eq!(irq_from_raw(bit), f);
        }
        assert_eq!(DIO_IRQ_MASK, 0x007F_02C0);
    }

    #[test]
    fn status_fields_and_freq_offset() {
        assert_eq!(cmd_status(0x06), CMD_STATUS_DATA);
        assert_eq!(cmd_status(0x05), CMD_STATUS_OK);
        assert_eq!(chip_mode(0x14), 4);
        assert_eq!(freq_offset_hz([0x00, 0x01, 0x00]), 256);
        assert_eq!(freq_offset_hz([0xFF, 0xFF, 0xFF]), -1);
        assert_eq!(freq_offset_hz([0x80, 0x00, 0x00]), -8_388_608);
    }

    #[test]
    fn band_split() {
        assert!(!is_hf(960_000_000));
        assert!(is_hf(2_400_000_000));
        assert_eq!(rx_path(869_000_000), RX_PATH_LF);
        assert_eq!(rx_path(2_400_000_000), RX_PATH_HF);
        assert_eq!(power_range(2_400_000_000), HF_POWER_DBM);
    }
}
