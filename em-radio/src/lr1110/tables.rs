//! LR1110 lookup tables and pure argument encoders and decoders. Byte layouts
//! follow Semtech's lr11xx_driver (SWDR001); the values the driver picks
//! follow ZephCore's `lr11xx_lora.c`.

use super::regs::*;
use super::{BANDWIDTHS, RfSwitchConfig};
use crate::timing::ldro_enabled;
use crate::types::{Irq, ModemConfig};

/// CAD symbols the radio service programs; the base peak in
/// [`ChipCaps`](crate::ChipCaps) is for this count.
pub const DEFAULT_CAD_SYMBOLS: u8 = 4;

/// Floor of the chip TX safeguard, ms (ZephCore `lr11xx_tx_start`).
pub const TX_TIMEOUT_FLOOR_MS: u32 = 10_000;

/// SetModulationParams bandwidth code, if supported.
pub fn bw_code(bw_hz: u32) -> Option<u8> {
    BANDWIDTHS
        .iter()
        .find(|(hz, _)| *hz == bw_hz)
        .map(|&(_, code)| code)
}

/// SetTcxoMode voltage code (`lr11xx_system_tcxo_supply_voltage_t`): the
/// highest step not above `mv`, 1.6 V below that.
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

/// Microseconds to 32.768 kHz RTC steps, rounded up, saturated at 24 bits
/// (ZephCore `lr11xx_tcxo_steps`, there in whole ms).
pub fn us_to_rtc_steps_ceil(us: u32) -> u32 {
    (u64::from(us) * u64::from(RTC_HZ))
        .div_ceil(1_000_000)
        .min(0x00FF_FFFF) as u32
}

/// Milliseconds to 32.768 kHz RTC steps, floor, saturated at 24 bits
/// (`zc_lora_ms_to_steps24`). Semtech's own helper overflows above 131 s.
pub fn ms_to_rtc_steps24(ms: u32) -> u32 {
    (u64::from(ms) * u64::from(RTC_HZ) / 1000).min(0x00FF_FFFF) as u32
}

/// The low three bytes of a 24-bit value, big-endian.
pub fn be24(v: u32) -> [u8; 3] {
    let [_, a, b, c] = v.to_be_bytes();
    [a, b, c]
}

/// SetTcxoMode arguments: voltage code, start-up time in RTC steps.
pub fn tcxo_args(mv: u16, startup_us: u32) -> [u8; 4] {
    let [a, b, c] = be24(us_to_rtc_steps_ceil(startup_us));
    [tcxo_voltage_code(mv), a, b, c]
}

/// CalibImage arguments for the band `freq_hz` ± `margin_mhz`, `freq_hz` taken
/// in whole MHz: floor of the low edge and ceiling of the high edge on the
/// 4 MHz grid (`lr11xx_system_calibrate_image_in_mhz`).
pub fn calib_image_args(freq_hz: u32, margin_mhz: u32) -> [u8; 2] {
    let f = freq_hz / 1_000_000;
    let lo = f.saturating_sub(margin_mhz) / IMAGE_CAL_STEP_MHZ;
    let hi = (f + margin_mhz).div_ceil(IMAGE_CAL_STEP_MHZ);
    [
        u8::try_from(lo).unwrap_or(u8::MAX),
        u8::try_from(hi).unwrap_or(u8::MAX),
    ]
}

/// SetDioAsRfSwitch arguments, in the order the chip takes them.
pub fn rf_switch_args(sw: &RfSwitchConfig) -> [u8; 8] {
    [
        sw.enable, sw.standby, sw.rx, sw.tx, sw.tx_hp, sw.tx_hf, sw.gnss, sw.wifi,
    ]
}

/// SetModulationParams arguments: SF, BW code, CR (1..=4 for 4/5..4/8,
/// short interleaver), LDRO.
pub fn modulation_args(cfg: &ModemConfig, bw: u8) -> [u8; 4] {
    [
        cfg.sf,
        bw,
        cfg.cr.saturating_sub(4),
        u8::from(ldro_enabled(cfg.sf, cfg.bw_hz)),
    ]
}

/// SetPacketParams arguments: preamble, explicit header, payload length,
/// CRC on, standard IQ.
pub fn packet_args(preamble: u16, len: u8) -> [u8; 6] {
    let [p_hi, p_lo] = preamble.to_be_bytes();
    [p_hi, p_lo, HEADER_EXPLICIT, len, CRC_ON, IQ_STANDARD]
}

/// SetPaConfig arguments: high-power PA on VBAT.
pub fn pa_config_args(duty_cycle: u8, hp_sel: u8) -> [u8; 4] {
    [PA_SEL_HP, PA_SUPPLY_VBAT, duty_cycle, hp_sel]
}

/// SetTxParams arguments: power in dBm (two's complement), 48 µs ramp.
pub fn tx_params_args(dbm: i8) -> [u8; 2] {
    [dbm.to_be_bytes()[0], RAMP_48_US]
}

/// SetCadParams arguments: exit to STDBY_RC, so the timeout field is unused
/// and zero.
pub fn cad_params_args(symbols: u8, peak: u8, min: u8) -> [u8; 7] {
    [symbols, peak, min, CAD_EXIT_STANDBY_RC, 0, 0, 0]
}

/// SetSleep arguments: config (bit 0 warm start, bit 1 RTC wake-up, off),
/// then a zero 32-bit sleep time.
pub fn sleep_args(warm: bool) -> [u8; 5] {
    [if warm { SLEEP_WARM } else { SLEEP_COLD }, 0, 0, 0, 0]
}

/// WriteRegMemMask32 arguments of the high-ACP workaround: address, mask,
/// data (bit 30 cleared), each 32-bit big-endian.
pub fn high_acp_args() -> [u8; 12] {
    let mut a = [0u8; 12];
    a[..4].copy_from_slice(&HIGH_ACP_REG.to_be_bytes());
    a[4..8].copy_from_slice(&HIGH_ACP_MASK.to_be_bytes());
    a
}

/// Time on air in ms, rounded up, as Semtech computes it
/// (`lr11xx_radio_get_lora_time_on_air_in_ms`, the short-interleaver,
/// explicit-header, CRC-on branch): the airtime ZephCore scales its TX
/// timeout from. 0 for an unconfigured modem.
pub fn time_on_air_ms(cfg: &ModemConfig, len: usize) -> u32 {
    if cfg.bw_hz == 0 || !(5..=12).contains(&cfg.sf) || !(5..=8).contains(&cfg.cr) {
        return 0;
    }
    let sf = i64::from(cfg.sf);
    let fine_sync = i64::from(cfg.sf <= 6);
    let ldro = i64::from(ldro_enabled(cfg.sf, cfg.bw_hz));
    let total_bytes = i64::try_from(len).unwrap_or(i64::MAX / 16).min(1 << 20) + 2;
    let bits_per_symbol = sf - 2 * ldro;
    let header_bits = sf * 4 + fine_sync * 8 - 8 - 20;
    let payload_bits = (8 * total_bytes - header_bits).max(0);
    let den = 4 * bits_per_symbol;
    let data_symbols = (payload_bits + den - 1) / den * i64::from(cfg.cr) + 8;
    let intermed = i64::from(cfg.preamble_len) + 4 + 2 * fine_sync + data_symbols;
    let numerator = (4 * intermed + 1) * (1 << (sf - 2)) - 1;
    let numerator = u64::try_from(numerator).unwrap_or(0);
    let ms = (1000 * numerator).div_ceil(u64::from(cfg.bw_hz));
    u32::try_from(ms).unwrap_or(u32::MAX)
}

/// SetTx timeout in RTC steps for a `len`-byte frame: airtime +25% +500 ms,
/// at least 10 s, saturated at 24 bits (ZephCore `lr11xx_tx_start`).
pub fn tx_timeout_steps(cfg: &ModemConfig, len: usize) -> u32 {
    let air = time_on_air_ms(cfg, len);
    let ms = air
        .saturating_add(air / 4)
        .saturating_add(500)
        .max(TX_TIMEOUT_FLOOR_MS);
    ms_to_rtc_steps24(ms)
}

/// Base CAD detection peak (ZephCore `lr11xx_cad_detect_peak`, from Semtech's
/// `ral_lr11xx_get_lora_cad_det_peak`): per-bandwidth rows for SF5..=SF12,
/// the row below 125 kHz measured by ZephCore as the 125 kHz row minus 7.
/// SF outside 5..=12 reads as SF9; 4..=7 symbols take one off, 8 or more two.
pub fn cad_det_peak(sf: u8, bw_hz: u32, symbols: u8) -> u8 {
    const BW500: [u8; 8] = [65, 70, 77, 85, 78, 80, 79, 82];
    const BW250: [u8; 8] = [60, 61, 64, 72, 63, 71, 73, 75];
    const BW125: [u8; 8] = [56, 52, 52, 58, 58, 62, 66, 68];
    const BW_SUB125: [u8; 8] = [49, 45, 45, 51, 51, 55, 59, 61];
    let sf = if (5..=12).contains(&sf) { sf } else { 9 };
    let row = match bw_hz {
        500_000.. => &BW500,
        250_000.. => &BW250,
        125_000.. => &BW125,
        _ => &BW_SUB125,
    };
    let peak = row[usize::from(sf - 5)];
    match symbols {
        8.. => peak - 2,
        4.. => peak - 1,
        _ => peak,
    }
}

const IRQ_MAP: [(u32, Irq); 9] = [
    (IRQ_TX_DONE, Irq::TX_DONE),
    (IRQ_RX_DONE, Irq::RX_DONE),
    (IRQ_PREAMBLE_DETECTED, Irq::PREAMBLE_DETECTED),
    (IRQ_SYNC_WORD_HEADER_VALID, Irq::HEADER_VALID),
    (IRQ_HEADER_ERROR, Irq::HEADER_ERR),
    (IRQ_CRC_ERROR, Irq::CRC_ERR),
    (IRQ_CAD_DONE, Irq::CAD_DONE),
    (IRQ_CAD_DETECTED, Irq::CAD_DETECTED),
    (IRQ_TIMEOUT, Irq::TIMEOUT),
];

/// Chip IRQ word to [`Irq`]. The combined sync-word/header-valid bit reads as
/// `HEADER_VALID`; CMD_ERROR, ERROR and the non-LoRa bits are dropped.
pub fn irq_from_raw(raw: u32) -> Irq {
    IRQ_MAP
        .iter()
        .filter(|(bit, _)| raw & bit != 0)
        .fold(Irq::empty(), |acc, &(_, f)| acc | f)
}

/// [`Irq`] to the chip IRQ word. `SYNC_WORD_VALID` shares the header-valid
/// bit.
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

/// A header error while a valid header is latched is a foreign signal over
/// our frame, not its end: it is not reported (ZephCore `lr11xx_irq_get`).
pub fn suppress_header_error(raw: u32) -> u32 {
    if raw & IRQ_HEADER_ERROR != 0 && raw & IRQ_SYNC_WORD_HEADER_VALID != 0 {
        raw & !IRQ_HEADER_ERROR
    } else {
        raw
    }
}

/// Command status of a stat1 byte: bits 3:1. Bits 7:4 are reserved and
/// ignored (ZephCore `lr11xx_hal_zephyr.c` masks too), so a chip that sets one
/// still reads as CMD_DATA. The mask is three bits wide, not two: a
/// floating-high MISO (0xFF) gives 7, never CMD_DATA (3).
pub fn cmd_status(stat1: u8) -> u8 {
    (stat1 >> 1) & 0x07
}

/// Chip mode of a stat2 byte (bits 3:1).
pub fn chip_mode(stat2: u8) -> u8 {
    (stat2 & 0x0F) >> 1
}

/// Whether stat2 says the chip runs its application firmware from flash
/// (bit 0); clear in the bootloader.
pub fn runs_from_flash(stat2: u8) -> bool {
    stat2 & 0x01 != 0
}

/// Whether a stat2 byte names a reset as the last start of the chip (bits 7:4). A wake from sleep
/// is none.
pub fn was_reset(stat2: u8) -> bool {
    (RESET_ANALOG..=RESET_WATCHDOG).contains(&(stat2 >> 4))
}

/// An RSSI byte (GetRssiInst, GetPacketStatus): minus half the value, dBm.
pub fn rssi_dbm(raw: u8) -> i16 {
    -i16::from(raw >> 1)
}

/// GetPacketStatus (LoRa): packet RSSI in dBm and the SNR in quarter dB.
pub fn packet_status(b: [u8; 3]) -> (i16, i8) {
    (rssi_dbm(b[0]), i8::from_be_bytes([b[1]]))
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
    fn bandwidth_codes() {
        assert_eq!(bw_code(62_500), Some(0x03));
        assert_eq!(bw_code(10_417), Some(0x08));
        assert_eq!(bw_code(500_000), Some(0x06));
        assert_eq!(bw_code(7_812), None);
        assert_eq!(bw_code(203_000), None);
        assert_eq!(bw_code(0), None);
    }

    #[test]
    fn tcxo_codes_and_steps() {
        assert_eq!(tcxo_voltage_code(0), 0x00);
        assert_eq!(tcxo_voltage_code(1600), 0x00);
        assert_eq!(tcxo_voltage_code(1700), 0x01);
        assert_eq!(tcxo_voltage_code(1800), 0x02);
        assert_eq!(tcxo_voltage_code(2200), 0x03);
        assert_eq!(tcxo_voltage_code(2400), 0x04);
        assert_eq!(tcxo_voltage_code(2700), 0x05);
        assert_eq!(tcxo_voltage_code(3000), 0x06);
        assert_eq!(tcxo_voltage_code(u16::MAX), 0x07);
        // 5 ms = 163.84 steps, rounded up: ZephCore's figure.
        assert_eq!(us_to_rtc_steps_ceil(5000), 164);
        assert_eq!(us_to_rtc_steps_ceil(0), 0);
        assert_eq!(us_to_rtc_steps_ceil(1), 1);
        assert_eq!(us_to_rtc_steps_ceil(u32::MAX), 0x00FF_FFFF);
        assert_eq!(tcxo_args(1600, 5000), [0x00, 0x00, 0x00, 0xA4]);
    }

    #[test]
    fn rtc_steps() {
        assert_eq!(ms_to_rtc_steps24(10_000), 0x05_0000);
        assert_eq!(ms_to_rtc_steps24(1000), 32_768);
        assert_eq!(ms_to_rtc_steps24(0), 0);
        // 512 s is the 24-bit limit; beyond saturates instead of wrapping.
        assert_eq!(ms_to_rtc_steps24(511_999), 0x00FF_FFDF);
        assert_eq!(ms_to_rtc_steps24(600_000), 0x00FF_FFFF);
        assert_eq!(ms_to_rtc_steps24(u32::MAX), 0x00FF_FFFF);
        assert_eq!(be24(0x0012_3456), [0x12, 0x34, 0x56]);
    }

    #[test]
    fn calib_image_grid() {
        // 869 MHz: 867/4 = 216.75 -> 216, 871/4 = 217.75 -> 218.
        assert_eq!(calib_image_args(869_618_000, 2), [0xD8, 0xDA]);
        // 865/4 -> 216, 873/4 = 218.25 -> 219.
        assert_eq!(calib_image_args(869_618_000, 4), [0xD8, 0xDB]);
        // On the grid both edges stay put.
        assert_eq!(calib_image_args(910_000_000, 2), [227, 228]);
        assert_eq!(calib_image_args(150_000_000, 2), [37, 38]);
        assert_eq!(calib_image_args(960_000_000, 4), [239, 241]);
        assert_eq!(calib_image_args(0, 4), [0, 1]);
        assert_eq!(calib_image_args(u32::MAX, 4), [255, 255]);
    }

    #[test]
    fn frame_arguments() {
        let sw = RfSwitchConfig {
            enable: 0x0F,
            standby: 0x00,
            rx: 0x09,
            tx: 0x0B,
            tx_hp: 0x0A,
            tx_hf: 0x00,
            gnss: 0x04,
            wifi: 0x00,
        };
        assert_eq!(
            rf_switch_args(&sw),
            [0x0F, 0x00, 0x09, 0x0B, 0x0A, 0x00, 0x04, 0x00]
        );
        assert_eq!(
            modulation_args(&cfg(8, 62_500, 5, 16), 0x03),
            [0x08, 0x03, 0x01, 0x00]
        );
        assert_eq!(
            modulation_args(&cfg(12, 125_000, 5, 16), 0x04),
            [0x0C, 0x04, 0x01, 0x01]
        );
        assert_eq!(packet_args(16, 0xFF), [0x00, 0x10, 0x00, 0xFF, 0x01, 0x00]);
        assert_eq!(packet_args(0x1234, 7), [0x12, 0x34, 0x00, 7, 0x01, 0x00]);
        assert_eq!(pa_config_args(4, 7), [0x01, 0x01, 0x04, 0x07]);
        assert_eq!(tx_params_args(22), [0x16, 0x02]);
        assert_eq!(tx_params_args(-9), [0xF7, 0x02]);
        assert_eq!(
            cad_params_args(4, 44, 10),
            [0x04, 0x2C, 0x0A, 0x00, 0x00, 0x00, 0x00]
        );
        assert_eq!(sleep_args(false), [0x00, 0, 0, 0, 0]);
        assert_eq!(sleep_args(true), [0x01, 0, 0, 0, 0]);
        assert_eq!(
            high_acp_args(),
            [0x00, 0xF3, 0x00, 0x54, 0x40, 0, 0, 0, 0, 0, 0, 0]
        );
    }

    /// ZephCore's `zc_lora_ldro`, integer division first.
    fn zephcore_ldro(sf: u8, bw_hz: u32) -> bool {
        bw_hz != 0 && sf <= 12 && ((1u64 << sf) * 1_000_000) / u64::from(bw_hz) > 16_380
    }

    #[test]
    fn ldro_matches_zephcore_on_every_bandwidth() {
        for (bw, _) in BANDWIDTHS {
            for sf in 5..=12 {
                assert_eq!(ldro_enabled(sf, bw), zephcore_ldro(sf, bw), "sf{sf} bw{bw}");
            }
        }
        assert!(!ldro_enabled(8, 62_500));
        assert!(ldro_enabled(11, 125_000));
        assert!(ldro_enabled(12, 125_000));
        assert!(!ldro_enabled(10, 125_000));
    }

    /// `lr11xx_radio_get_lora_time_on_air_numerator`, short interleaver, as
    /// literal as Rust allows.
    fn semtech_toa(c: &ModemConfig, len: u32) -> u32 {
        let sf = i32::from(c.sf);
        let fine = i32::from(sf <= 6);
        let total = len as i32 + 2;
        let tbs = sf - 2 * i32::from(ldro_enabled(c.sf, c.bw_hz));
        let hdr = sf * 4 + fine * 8 - 8 - 20;
        let pl = (8 * total - hdr).max(0);
        let cn = pl;
        let cd = 4 * tbs;
        let sym = (cn + cd - 1) / cd * (i32::from(c.cr - 4) + 4) + 8;
        let inter = u32::from(c.preamble_len) + 4 + 2 * fine as u32 + sym as u32;
        let num = (4 * inter + 1) * (1 << (sf - 2)) - 1;
        (1000 * num).div_ceil(c.bw_hz)
    }

    #[test]
    fn airtime_matches_semtech() {
        for &(sf, bw) in &[
            (5, 500_000),
            (6, 125_000),
            (7, 62_500),
            (8, 62_500),
            (10, 250_000),
            (11, 125_000),
            (12, 125_000),
        ] {
            for cr in 5..=8 {
                for len in [0u32, 1, 10, 50, 100, 255] {
                    let c = cfg(sf, bw, cr, 16);
                    assert_eq!(time_on_air_ms(&c, len as usize), semtech_toa(&c, len));
                }
            }
        }
        // MeshCore default SF8/62.5k/CR4/5, 10 bytes.
        assert_eq!(time_on_air_ms(&cfg(8, 62_500, 5, 16), 10), 178);
        assert_eq!(time_on_air_ms(&cfg(8, 0, 5, 16), 10), 0);
        assert_eq!(time_on_air_ms(&cfg(4, 125_000, 5, 16), 10), 0);
        assert_eq!(time_on_air_ms(&cfg(8, 125_000, 9, 16), 10), 0);
        let _ = time_on_air_ms(&cfg(12, 10_417, 8, u16::MAX), usize::MAX);
    }

    #[test]
    fn tx_timeout_floor_and_scaling() {
        // Short frames hit the 10 s floor.
        assert_eq!(tx_timeout_steps(&cfg(8, 62_500, 5, 16), 10), 0x05_0000);
        assert_eq!(tx_timeout_steps(&cfg(8, 62_500, 5, 16), 255), 0x05_0000);
        // SF12/BW10.4 255 bytes is far beyond 10 s: scaled.
        let slow = cfg(12, 10_417, 8, 16);
        let air = time_on_air_ms(&slow, 255);
        assert!(air > 10_000);
        assert_eq!(
            tx_timeout_steps(&slow, 255),
            ms_to_rtc_steps24(air + air / 4 + 500)
        );
    }

    #[test]
    fn cad_peak_cells() {
        assert_eq!(cad_det_peak(7, 62_500, 4), 44);
        assert_eq!(cad_det_peak(7, 125_000, 4), 51);
        assert_eq!(cad_det_peak(8, 500_000, 4), 84);
        assert_eq!(cad_det_peak(7, 250_000, 4), 63);
        assert_eq!(cad_det_peak(12, 10_417, 4), 60);
        assert_eq!(cad_det_peak(5, 62_500, 4), 48);
        // Symbol correction: none below 4, -1 for 4..=7, -2 from 8.
        assert_eq!(cad_det_peak(7, 62_500, 1), 45);
        assert_eq!(cad_det_peak(7, 62_500, 2), 45);
        assert_eq!(cad_det_peak(7, 62_500, 8), 43);
        assert_eq!(cad_det_peak(7, 62_500, 16), 43);
        // Out-of-range SF reads the SF9 cell.
        assert_eq!(cad_det_peak(4, 125_000, 4), 57);
        assert_eq!(cad_det_peak(13, 500_000, 4), 77);
        assert_eq!(cad_det_peak(0, 0, 0), 51);
        // Every cell programs inside the driver's clamp.
        for (bw, _) in BANDWIDTHS {
            for sf in 5..=12 {
                let p = cad_det_peak(sf, bw, 4);
                assert!((super::super::CAD_PEAK_MIN..=super::super::CAD_PEAK_MAX).contains(&p));
            }
        }
    }

    #[test]
    fn irq_mapping() {
        assert_eq!(IRQ_ALL, 0x0BFF_CFFC);
        assert_eq!(DIO_IRQ_MASK, 0x0000_07EC);
        assert_eq!(irq_from_raw(IRQ_ALL), Irq::all() - Irq::SYNC_WORD_VALID);
        assert_eq!(
            irq_from_raw(IRQ_ERROR | IRQ_CMD_ERROR | (1 << 19)),
            Irq::empty()
        );
        for (bit, f) in IRQ_MAP {
            assert_eq!(irq_from_raw(bit), f);
            assert_eq!(irq_to_raw(f), bit);
        }
        assert_eq!(irq_from_raw(1 << 2), Irq::TX_DONE);
        assert_eq!(irq_from_raw(1 << 3), Irq::RX_DONE);
        assert_eq!(irq_from_raw(1 << 4), Irq::PREAMBLE_DETECTED);
        assert_eq!(irq_from_raw(1 << 5), Irq::HEADER_VALID);
        assert_eq!(irq_from_raw(1 << 6), Irq::HEADER_ERR);
        assert_eq!(irq_from_raw(1 << 7), Irq::CRC_ERR);
        assert_eq!(irq_from_raw(1 << 8), Irq::CAD_DONE);
        assert_eq!(irq_from_raw(1 << 9), Irq::CAD_DETECTED);
        assert_eq!(irq_from_raw(1 << 10), Irq::TIMEOUT);
        assert_eq!(irq_to_raw(Irq::SYNC_WORD_VALID), IRQ_SYNC_WORD_HEADER_VALID);
        assert_eq!(irq_to_raw(Irq::RX_PROGRESS), 0x0000_0070);
    }

    #[test]
    fn header_error_suppression() {
        let both = IRQ_HEADER_ERROR | IRQ_SYNC_WORD_HEADER_VALID | IRQ_RX_DONE;
        assert_eq!(
            suppress_header_error(both),
            IRQ_SYNC_WORD_HEADER_VALID | IRQ_RX_DONE
        );
        assert_eq!(suppress_header_error(IRQ_HEADER_ERROR), IRQ_HEADER_ERROR);
        assert_eq!(
            suppress_header_error(IRQ_SYNC_WORD_HEADER_VALID),
            IRQ_SYNC_WORD_HEADER_VALID
        );
    }

    #[test]
    fn status_bytes() {
        // Stat1: bit 0 IRQ pending, bits 3:1 command status.
        assert_eq!(cmd_status(0x06), CMD_STATUS_DATA);
        assert_eq!(cmd_status(0x07), CMD_STATUS_DATA);
        assert_eq!(cmd_status(0x05), 2);
        assert_eq!(cmd_status(0x00), 0);
        // A floating-high MISO is not CMD_DATA (a 2-bit mask would say it is).
        assert_ne!(cmd_status(0xFF), CMD_STATUS_DATA);
        assert_eq!(cmd_status(0xFF), 7);
        // Reserved bits 7:4 do not hide CMD_DATA.
        assert_eq!(cmd_status(0x16), CMD_STATUS_DATA);
        assert_eq!(cmd_status(0xF6), CMD_STATUS_DATA);
        assert_eq!(cmd_status(0x87), CMD_STATUS_DATA);
        assert_eq!(cmd_status(0x14), 2);
        // Stat2: bit 0 from flash, bits 3:1 chip mode, 7:4 reset status.
        assert_eq!(chip_mode(0x09), CHIP_MODE_RX);
        assert_eq!(chip_mode(0x23), 1);
        assert_eq!(chip_mode(0xFE), 7);
        assert!(runs_from_flash(0x03));
        assert!(!runs_from_flash(0x02));
    }

    #[test]
    fn rssi_and_packet_status() {
        assert_eq!(packet_status([0x50, 0xF6, 0x00]), (-40, -10));
        assert_eq!(packet_status([0xFF, 0x7F, 0x00]), (-127, 127));
        assert_eq!(packet_status([0x00, 0x80, 0x00]), (0, -128));
        assert_eq!(packet_status([0x01, 0x00, 0x00]), (0, 0));
        assert_eq!(rssi_dbm(0xFF), -127);
        assert_eq!(rssi_dbm(0xC8), -100);
        assert_eq!(rssi_dbm(0), 0);
    }
}
