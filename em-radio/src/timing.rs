//! LoRa timing arithmetic: time on air and the bounds derived from it.
//!
//! Pure integer functions of the modem parameters, host-tested. The formulas
//! follow the Semtech SX126x datasheet (§6.1.4) as ZephCore applies them
//! (`LoRaRadio::getEstAirtimeFor`, `zc_lora_timing.h`).

use crate::types::{DcWindow, ModemConfig};

/// Symbol duration in microseconds above which low-data-rate optimisation
/// (LDRO) is enabled: 16.38 ms, the rule ZephCore's driver and airtime
/// estimate share.
pub const LDRO_SYMBOL_US: u64 = 16_380;

/// Preamble length upstream MeshCore uses for a spreading factor
/// (`RadioLibWrapper::preambleLengthForSF`): 32 symbols up to SF8, else 16.
pub fn preamble_len_for_sf(sf: u8) -> u16 {
    if sf <= 8 { 32 } else { 16 }
}

/// Whether LDRO is on for this SF/BW: symbol time greater than 16.38 ms.
///
/// Both ends of a link must agree on LDRO, so the driver programs exactly
/// this value and [`time_on_air_ms`] uses it too.
pub fn ldro_enabled(sf: u8, bw_hz: u32) -> bool {
    if bw_hz == 0 || sf > 12 {
        return false;
    }
    (1u64 << sf) * 1_000_000 > LDRO_SYMBOL_US * u64::from(bw_hz)
}

/// Time on air of a `len`-byte LoRa frame, in whole milliseconds (floor).
///
/// Explicit header, payload CRC on, as MeshCore transmits. SF5/SF6 carry the
/// SX126x's two extra sync symbols and eight fewer header bits. The SF is
/// clamped to 5..=12 and the coding rate to 5..=8 as ZephCore does; a zero
/// bandwidth yields 0.
///
/// ZephCore computes the same expression in `f32` and truncates, so the two
/// can differ by 1 ms where the exact value sits on a millisecond boundary.
pub fn time_on_air_ms(cfg: &ModemConfig, len: usize) -> u32 {
    if cfg.bw_hz == 0 {
        return 0;
    }
    let sf = cfg.sf.clamp(5, 12);
    let cr = i64::from(cfg.cr.clamp(5, 8));
    let fine_sync = sf <= 6;
    let de = i64::from(ldro_enabled(sf, cfg.bw_hz));
    let sf_i = i64::from(sf);
    // Saturate: a frame longer than a u32 of bytes is not a radio frame, and
    // the bound keeps every product below in range (at most 2^41 quarter
    // symbols).
    let len = i64::from(u32::try_from(len).unwrap_or(u32::MAX));

    // Quarter symbols, so the 4.25-symbol sync/SFD term stays exact.
    let preamble_q = i64::from(cfg.preamble_len) * 4 + 17 + if fine_sync { 8 } else { 0 };
    let num = 8 * len - 4 * sf_i + 28 + 16 - if fine_sync { 8 } else { 0 };
    let den = 4 * (sf_i - 2 * de);
    let blocks = if num > 0 { (num + den - 1) / den } else { 0 };
    let payload_sym = 8 + blocks * cr;
    let total_q = preamble_q + 4 * payload_sym;

    let total_q = u128::try_from(total_q).unwrap_or(0);
    let ms = (total_q << sf) * 1000 / (4 * u128::from(cfg.bw_hz));
    u32::try_from(ms).unwrap_or(u32::MAX)
}

/// Preamble grace for the RX-busy gate: (preamble + 8) symbols, rounded up to
/// a whole millisecond. An unconfigured modem (zero bandwidth or SF outside
/// 5..=12) yields 1000 ms. Port of `zc_lora_preamble_grace_ms`.
pub fn preamble_grace_ms(sf: u8, bw_hz: u32, preamble_len: u16) -> u32 {
    if bw_hz == 0 || !(5..=12).contains(&sf) {
        return 1000;
    }
    let us = ((u64::from(preamble_len) + 8) << sf) * 1_000_000 / u64::from(bw_hz);
    u32::try_from(us.div_ceil(1000)).unwrap_or(u32::MAX)
}

/// Preamble symbols that must land in one open RX window for detection
/// (`CONFIG_ZEPHCORE_LORA_DC_MIN_SYMBOLS`, default 8).
pub const DC_MIN_SYMBOLS: u16 = 8;
/// Percentage the deaf-time budget is derated (`CONFIG_ZEPHCORE_LORA_DC_MARGIN_PCT`).
pub const DC_MARGIN_PCT: u32 = 5;
/// Floor of the duty-cycle watchdog period.
pub const DC_WATCHDOG_MIN_MS: u32 = 250;

/// Detection symbols `D` for a spreading factor: 8 from SF7, else 12
/// (`rxDutyDetectSymbols`).
pub fn dc_detect_symbols(sf: u8) -> u16 {
    if sf >= 7 { DC_MIN_SYMBOLS } else { 12 }
}

/// RX duty-cycle window for `cfg` and a chip wake time of `wake_us`; `None`
/// means continuous RX. Port of `LoRaRadio::startReceive`, integer for integer:
///
/// * catch: `sleep + wake <= (P - 2D - 1) * Tsym`, derated by [`DC_MARGIN_PCT`]
/// * complete: `2R + S >= (P + 14) * Tsym`
/// * floor: `R >= (D + 1) * Tsym`
pub fn dc_window(cfg: &ModemConfig, wake_us: u32) -> Option<DcWindow> {
    let d = u32::from(dc_detect_symbols(cfg.sf));
    let p = u32::from(cfg.preamble_len);
    if cfg.bw_hz == 0 || cfg.sf > 31 || p <= 2 * d + 1 {
        return None;
    }
    let sym_us = u32::try_from((1u64 << cfg.sf) * 1_000_000 / u64::from(cfg.bw_hz)).ok()?;
    let deaf_budget_us = (p - 2 * d - 1).checked_mul(sym_us)?;
    let margin_us =
        u32::try_from(u64::from(deaf_budget_us) * u64::from(DC_MARGIN_PCT) / 100).ok()?;
    let deaf_us = deaf_budget_us - margin_us;
    if deaf_us <= wake_us.saturating_add(2000) {
        return None;
    }
    let sleep_us = deaf_us - wake_us;
    let complete_us = (p + 14).checked_mul(sym_us)?;
    let mut rx_us = (d + 1).checked_mul(sym_us)?;
    if complete_us > sleep_us {
        // ZephCore writes `(complete - sleep + 1) / 2`, which is div_ceil(2).
        let need = (complete_us - sleep_us).div_ceil(2);
        if rx_us < need {
            rx_us = need;
        }
    }
    Some(DcWindow { rx_us, sleep_us })
}

/// Duty-cycle watchdog period: `max(250 ms, 2 * preamble grace)`.
pub fn dc_watchdog_ms(cfg: &ModemConfig) -> u32 {
    let grace = preamble_grace_ms(cfg.sf, cfg.bw_hz, cfg.preamble_len);
    DC_WATCHDOG_MIN_MS.max(grace.saturating_mul(2))
}

/// Percentage of each cycle the receiver is asleep: `sleep * 100 / (rx + sleep + wake)`.
pub fn dc_off_pct(w: &DcWindow, wake_us: u32) -> u32 {
    let total = u64::from(w.rx_us) + u64::from(w.sleep_us) + u64::from(wake_us);
    if total == 0 {
        return 0;
    }
    u32::try_from(u64::from(w.sleep_us) * 100 / total).unwrap_or(100)
}

/// Upper bound on a frame's payload phase: airtime of a 255-byte frame at
/// CR 4/8 with LDRO on, +25% +100 ms. Bounds the HEADER_VALID latch, which
/// continuous RX has no timer to clear. Unconfigured yields 30 s. Port of
/// `zc_lora_max_payload_ms`.
pub fn max_payload_ms(sf: u8, bw_hz: u32) -> u32 {
    if bw_hz == 0 || !(5..=12).contains(&sf) {
        return 30_000;
    }
    let sf32 = u32::from(sf);
    let numer = 8 * 255 + 28 + 16 - 4 * sf32;
    let denom = 4 * (sf32 - 2);
    let n_sym = 8 + numer.div_ceil(denom) * 8;
    let us = (u64::from(n_sym) << sf) * 1_000_000 / u64::from(bw_hz);
    let ms = u32::try_from(us.div_ceil(1000)).unwrap_or(u32::MAX);
    ms.saturating_add(ms / 4).saturating_add(100)
}

/// Chip-side TX timeout for a `len`-byte frame, in milliseconds: airtime
/// +25% +500 ms, at least 10 s, at most 262 143 ms (the 24-bit timer field
/// at 64 steps per ms).
///
/// A hardware backstop only: the radio service's own TX_DONE wait
/// ([`tx_wait_budget_ms`](crate::service::tx_wait_budget_ms)) decides the
/// outcome.
pub fn tx_timeout_ms(cfg: &ModemConfig, len: usize) -> u32 {
    let air = time_on_air_ms(cfg, len);
    air.saturating_add(air / 4)
        .saturating_add(500)
        .clamp(10_000, 262_143)
}

/// How long to wait for a CAD run to finish: (symbols + 1) symbol times
/// +100 ms, at least 200 ms. Unconfigured yields 200 ms.
pub fn cad_timeout_ms(sf: u8, bw_hz: u32, symbols: u8) -> u32 {
    if bw_hz == 0 || !(5..=12).contains(&sf) {
        return 200;
    }
    let tsym_us = (1u64 << sf) * 1_000_000 / u64::from(bw_hz);
    let ms = (u64::from(symbols) + 1) * tsym_us / 1000 + 100;
    u32::try_from(ms).unwrap_or(u32::MAX).max(200)
}

/// Fewest symbols of a listen-before-talk CAD, and the default request.
pub const LBT_CAD_SYMBOLS_MIN: u8 = 4;

/// What a listen-before-talk slot adds to the CAD itself, in microseconds: the step from CAD-done
/// to transmit plus the PA ramp (ZephCore `LBT_TURNAROUND_US`).
pub const LBT_TURNAROUND_US: u32 = 3_000;

/// Symbols of the pre-TX CAD at `sf` when `want` are requested (ZephCore `lbtCadSymbolsFor`): the
/// request, halved (not below 4) until a packet whose preamble starts with the CAD keeps 9 symbols
/// of it for the receiver. 4, 8 and 16 fit up to SF8, only 4 from SF9.
pub fn lbt_cad_symbols_for(want: u8, sf: u8) -> u8 {
    let preamble = preamble_len_for_sf(sf);
    let mut n = want;
    while n > LBT_CAD_SYMBOLS_MIN && u16::from(n) + 9 > preamble {
        n /= 2;
    }
    n
}

/// Width of one listen-before-talk slot in ms, rounded up: a CAD of `cad_symbols` (capped by
/// [`lbt_cad_symbols_for`]) plus [`LBT_TURNAROUND_US`]. 0 (unknown) for an SF outside 5..=12 or no
/// bandwidth. Port of ZephCore `getLbtSlotMs`.
///
/// ZephCore works from the bandwidth setting in tenths of a kHz, not from the chip's exact value,
/// so `bw_hz` is rounded to 100 Hz first. The slot is printed, and narrow bandwidths at high SFs
/// would otherwise differ by a few ms.
pub fn lbt_slot_ms(sf: u8, bw_hz: u32, cad_symbols: u8) -> u32 {
    let bw_hz = bw_hz.saturating_add(50) / 100 * 100;
    if bw_hz == 0 || !(5..=12).contains(&sf) {
        return 0;
    }
    let tsym_us = (1u64 << sf) * 1_000_000 / u64::from(bw_hz);
    let us =
        u64::from(lbt_cad_symbols_for(cad_symbols, sf)) * tsym_us + u64::from(LBT_TURNAROUND_US);
    u32::try_from(us.div_ceil(1000)).unwrap_or(u32::MAX)
}

/// Milliseconds to a 24-bit SX126x timer count (15.625 µs steps),
/// saturating at 0xFF_FFFF.
pub fn ms_to_steps24(ms: u32) -> u32 {
    (u64::from(ms) * 64).min(0x00FF_FFFF) as u32
}

#[cfg(test)]
mod tests {
    extern crate std;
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

    /// ZephCore `LoRaRadio::getEstAirtimeFor`, transcribed in f32, with the
    /// preamble taken from the config rather than `preambleLengthForSF`.
    fn zephcore_f32(c: &ModemConfig, len: usize) -> u32 {
        let sf = c.sf.clamp(5, 12);
        let bw = c.bw_hz as f32 / 1000.0;
        let cr_val = c.cr.clamp(5, 8) as f32;
        let t_sym = (1u32 << sf) as f32 / (bw * 1000.0);
        let fine_sync = if sf <= 6 { 1.0f32 } else { 0.0 };
        let t_preamble = (c.preamble_len as f32 + 4.25 + 2.0 * fine_sync) * t_sym;
        let de = if t_sym > 0.01638 { 1.0f32 } else { 0.0 };
        let num = 8.0 * len as f32 - 4.0 * sf as f32 + 28.0 + 16.0 - 8.0 * fine_sync;
        let mut den = 4.0 * (sf as f32 - 2.0 * de);
        if den < 1.0 {
            den = 4.0;
        }
        let n_payload = 8.0 + ((num / den).ceil() * cr_val).max(0.0);
        let t_payload = n_payload * t_sym;
        ((t_preamble + t_payload) * 1000.0) as u32
    }

    const BWS: [u32; 10] = [
        7_812, 10_417, 15_625, 20_833, 31_250, 41_667, 62_500, 125_000, 250_000, 500_000,
    ];

    #[test]
    fn semtech_reference_points() {
        // SF7/BW125/CR4/5, 8-symbol preamble, 10 bytes: 41.216 ms.
        assert_eq!(time_on_air_ms(&cfg(7, 125_000, 5, 8), 10), 41);
        // SF12/BW125/CR4/5 (LDRO on), 8-symbol preamble, 255 bytes: 9019.39 ms.
        assert_eq!(time_on_air_ms(&cfg(12, 125_000, 5, 8), 255), 9019);
        // ZephCore's SF5 note: 126 bytes, BW62.5, CR4/8, 32-symbol preamble,
        // Semtech airtime 236.67 ms ("237 ms").
        assert_eq!(time_on_air_ms(&cfg(5, 62_500, 8, 32), 126), 236);
    }

    #[test]
    fn meshcore_default_preset() {
        // SF8/BW62.5/CR4/5, preamble 32: Tsym = 4.096 ms.
        let c = cfg(8, 62_500, 5, preamble_len_for_sf(8));
        // preamble 36.25 sym = 148.48 ms; 1 byte: num = 8-32+44 = 20 -> 1
        // block of 5 -> 13 sym = 53.248 ms; total 201.728.
        assert_eq!(time_on_air_ms(&c, 1), 201);
        // 255 bytes: num = 2052 -> ceil(2052/32)=65 -> 8+325 = 333 sym.
        // 333*4.096 = 1363.968 + 148.48 = 1512.448
        assert_eq!(time_on_air_ms(&c, 255), 1512);
    }

    #[test]
    fn matches_zephcore_float_within_one_ms() {
        let mut exact = 0u32;
        let mut off_by_one = 0u32;
        for sf in 5..=12u8 {
            for &bw in &BWS {
                for cr in 5..=8u8 {
                    for preamble in [8u16, 16, 32] {
                        let c = cfg(sf, bw, cr, preamble);
                        for len in 0..=255usize {
                            let a = time_on_air_ms(&c, len);
                            let b = zephcore_f32(&c, len);
                            let d = a.abs_diff(b);
                            assert!(
                                d <= 1,
                                "sf{sf} bw{bw} cr{cr} p{preamble} len{len}: {a} vs {b}"
                            );
                            if d == 0 {
                                exact += 1;
                            } else {
                                off_by_one += 1;
                            }
                        }
                    }
                }
            }
        }
        // The f32 path is the outlier, not the integer one: it must agree
        // nearly everywhere.
        assert!(
            off_by_one * 100 < exact,
            "{off_by_one} off-by-one of {exact}"
        );
    }

    /// `"key":value` from one vector line (flat keys, no nesting needed).
    fn field<'a>(line: &'a str, key: &str) -> &'a str {
        let pat = std::format!("\"{key}\":");
        let start = line.find(&pat).map(|i| i + pat.len()).expect(key);
        let rest = &line[start..];
        let end = rest.find([',', '}']).unwrap_or(rest.len());
        rest[..end].trim_matches('"')
    }

    /// ZephCore's adapter input normalisation for the bandwidth
    /// (`getEstAirtimeFor`: under 7 kHz is 125, then `bw_khz_to_enum` on the
    /// truncated kHz and `bandwidth_to_hz`, unknown values falling to 125).
    fn zephcore_bw_hz(bw_khz: f32) -> u32 {
        let bw = if bw_khz < 7.0 { 125.0 } else { bw_khz };
        match bw as u16 {
            7 => 7_812,
            10 => 10_417,
            15 => 15_625,
            20 => 20_833,
            31 => 31_250,
            41 => 41_667,
            62 => 62_500,
            250 => 250_000,
            500 => 500_000,
            200 | 203 => 203_000,
            400 | 406 => 406_000,
            800 | 812 => 812_000,
            1000 => 1_000_000,
            _ => 125_000,
        }
    }

    /// `vectors/airtime.json` (C++ oracle, ZephCore `getEstAirtimeFor`).
    /// The documented tolerance is 1 ms, each difference checked against
    /// the table; the integer form matches every SX126x case exactly, so
    /// exact equality is pinned. The preamble is the one ZephCore derives
    /// from the clamped SF. SX127x cases use the older frame format, which
    /// em-radio does not drive.
    #[test]
    fn airtime_vectors() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../ember-meshcore/vectors/airtime.json"
        );
        let text = std::fs::read_to_string(path).expect("airtime.json");
        let header = text.lines().next().expect("header");
        let declared: usize = field(header, "case_count").parse().unwrap();
        let (mut cases, mut checked) = (0usize, 0usize);
        for line in text.lines().filter(|l| l.starts_with("{\"expect\"")) {
            cases += 1;
            if field(line, "sx127x") == "true" {
                continue;
            }
            let id = field(line, "id");
            let sf: u8 = field(line, "sf").parse().unwrap();
            let bw_khz: f32 = field(line, "bw_khz").parse().unwrap();
            let cr: u8 = field(line, "cr").parse().unwrap();
            let len: usize = field(line, "len").parse().unwrap();
            let want_ms: u32 = field(line, "ms").parse().unwrap();
            let want_pre: u16 = field(line, "preamble_symbols").parse().unwrap();

            let preamble_len = preamble_len_for_sf(sf.clamp(5, 12));
            assert_eq!(preamble_len, want_pre, "{id}");
            let c = ModemConfig {
                freq_hz: 869_618_000,
                bw_hz: zephcore_bw_hz(bw_khz),
                sf,
                cr,
                tx_power_dbm: 22,
                sync_word: 0x12,
                preamble_len,
            };
            assert_eq!(
                time_on_air_ms(&c, len),
                want_ms,
                "{id}: sf{sf} bw{bw_khz} cr{cr} len{len}"
            );
            checked += 1;
        }
        assert_eq!(cases, declared);
        // 312 of the cases are SX127x.
        assert_eq!(checked, 1374);
    }

    #[test]
    fn time_on_air_is_monotonic_in_length() {
        let c = cfg(10, 250_000, 5, 16);
        let mut prev = 0;
        for len in 0..=255 {
            let t = time_on_air_ms(&c, len);
            assert!(t >= prev);
            prev = t;
        }
    }

    #[test]
    fn time_on_air_degenerate_inputs() {
        assert_eq!(time_on_air_ms(&cfg(8, 0, 5, 32), 10), 0);
        // Out-of-range SF/CR clamp rather than panic.
        assert_eq!(
            time_on_air_ms(&cfg(3, 125_000, 2, 8), 10),
            time_on_air_ms(&cfg(5, 125_000, 5, 8), 10)
        );
        assert_eq!(
            time_on_air_ms(&cfg(15, 125_000, 9, 8), 10),
            time_on_air_ms(&cfg(12, 125_000, 8, 8), 10)
        );
        // Huge lengths saturate instead of overflowing.
        assert_eq!(
            time_on_air_ms(&cfg(12, 7_812, 8, 65_535), usize::MAX),
            u32::MAX
        );
    }

    #[test]
    fn ldro_rule() {
        assert!(!ldro_enabled(10, 125_000)); // 8.19 ms
        assert!(ldro_enabled(11, 125_000)); // 16.384 ms
        assert!(ldro_enabled(10, 62_500)); // 16.384 ms
        assert!(!ldro_enabled(9, 62_500)); // 8.19 ms
        assert!(ldro_enabled(12, 250_000)); // 16.384 ms
        assert!(!ldro_enabled(11, 250_000));
        assert!(ldro_enabled(7, 7_812)); // 16.38 ms + a hair
        assert!(!ldro_enabled(8, 0));
        assert!(!ldro_enabled(13, 125_000));
    }

    #[test]
    fn preamble_rule() {
        assert_eq!(preamble_len_for_sf(5), 32);
        assert_eq!(preamble_len_for_sf(8), 32);
        assert_eq!(preamble_len_for_sf(9), 16);
        assert_eq!(preamble_len_for_sf(12), 16);
    }

    #[test]
    fn grace_and_payload_bounds() {
        // (32+8) * 4.096 ms = 163.84 -> 164.
        assert_eq!(preamble_grace_ms(8, 62_500, 32), 164);
        // (16+8) * 32.768 = 786.432 -> 787 (ZephCore's "~786 ms at SF12").
        assert_eq!(preamble_grace_ms(12, 125_000, 16), 787);
        assert_eq!(preamble_grace_ms(8, 0, 32), 1000);
        assert_eq!(preamble_grace_ms(4, 125_000, 32), 1000);
        assert_eq!(preamble_grace_ms(13, 125_000, 32), 1000);

        // SF8/BW62.5: numer = 2084-32 = 2052, denom 24 -> 86 blocks ->
        // 8+688 = 696 sym * 4.096 = 2850.816 -> 2851; +712 +100 = 3663.
        assert_eq!(max_payload_ms(8, 62_500), 3663);
        assert_eq!(max_payload_ms(8, 0), 30_000);
        assert_eq!(max_payload_ms(4, 62_500), 30_000);
        // Slowest preset must not overflow.
        assert!(max_payload_ms(12, 7_812) > 200_000);
    }

    #[test]
    fn tx_timeout_bounds() {
        let fast = cfg(7, 500_000, 5, 8);
        assert_eq!(tx_timeout_ms(&fast, 10), 10_000);
        let slow = cfg(12, 62_500, 8, 16);
        let air = time_on_air_ms(&slow, 255);
        assert_eq!(tx_timeout_ms(&slow, 255), air + air / 4 + 500);
        let slowest = cfg(12, 7_812, 8, 16);
        assert_eq!(tx_timeout_ms(&slowest, 255), 262_143);
    }

    #[test]
    fn cad_timeout_bounds() {
        assert_eq!(cad_timeout_ms(8, 62_500, 4), 200);
        // SF12/BW62.5: Tsym 65.536 ms; 5 symbols = 327 + 100 = 427.
        assert_eq!(cad_timeout_ms(12, 62_500, 4), 427);
        assert_eq!(cad_timeout_ms(12, 0, 4), 200);
    }

    #[test]
    fn lbt_symbols_fit_the_preamble() {
        for sf in 5..=8 {
            for want in [4, 8, 16] {
                assert_eq!(lbt_cad_symbols_for(want, sf), want, "sf{sf}");
            }
        }
        for sf in 9..=12 {
            for want in [4, 8, 16] {
                assert_eq!(lbt_cad_symbols_for(want, sf), 4, "sf{sf}");
            }
        }
        // Capped twice is capped once.
        assert_eq!(lbt_cad_symbols_for(lbt_cad_symbols_for(16, 9), 9), 4);
    }

    #[test]
    fn lbt_slot_widths() {
        // 4 * 2.048 ms + 3 ms = 11.192 ms, rounded up.
        assert_eq!(lbt_slot_ms(7, 62_500, 4), 12);
        assert_eq!(lbt_slot_ms(7, 62_500, 16), 36);
        // Exactly on a millisecond: 4 * 2 ms + 3 ms (SF10, 512 kHz is not a LoRa bandwidth).
        assert_eq!(lbt_slot_ms(10, 512_000, 4), 11);
        // SF9 and up always take 4 symbols.
        assert_eq!(lbt_slot_ms(9, 62_500, 16), lbt_slot_ms(9, 62_500, 4));
        for (sf, bw) in [
            (4, 62_500),
            (13, 62_500),
            (0, 62_500),
            (255, 62_500),
            (8, 0),
            (8, 49),
        ] {
            assert_eq!(lbt_slot_ms(sf, bw, 4), 0, "sf{sf} bw{bw}");
        }
        // No overflow at the far end, where a symbol rounds down to 0 us.
        assert_eq!(lbt_slot_ms(12, u32::MAX, 4), 3);
    }

    #[test]
    fn steps24_saturates() {
        assert_eq!(ms_to_steps24(0), 0);
        assert_eq!(ms_to_steps24(1000), 64_000);
        assert_eq!(ms_to_steps24(262_143), 0xFF_FFC0);
        assert_eq!(ms_to_steps24(262_144), 0xFF_FFFF);
        assert_eq!(ms_to_steps24(u32::MAX), 0xFF_FFFF);
    }

    // Golden values: hand computation of ZephCore LoRaRadio::startReceive
    // (D=8, margin 5 %). SF7/62.5 kHz: Tsym 2048 us; budget 15*2048=30720,
    // deaf 29184; wake 6500 -> sleep 22684; complete 46*2048=94208;
    // rx floor 18432 < (94208-22684+1)/2=35762 -> rx 35762;
    // off 2268400/64946 = 34.93 % (Kconfig help: ~34.9 %).
    fn dc_cfg(sf: u8, bw_hz: u32, p: u16) -> ModemConfig {
        ModemConfig {
            freq_hz: 910_525_000,
            bw_hz,
            sf,
            cr: 5,
            tx_power_dbm: 10,
            sync_word: 0x12,
            preamble_len: p,
        }
    }

    #[test]
    fn dc_sf7_with_tcxo() {
        let w = dc_window(&dc_cfg(7, 62_500, 32), 6500).unwrap();
        assert_eq!(
            w,
            DcWindow {
                rx_us: 35_762,
                sleep_us: 22_684
            }
        );
        assert_eq!(dc_off_pct(&w, 6500), 34);
    }

    #[test]
    fn dc_sf8_without_tcxo() {
        // Tsym 4096; deaf 58368; sleep 56868; rx (188416-56868+1)/2 = 65774.
        let w = dc_window(&dc_cfg(8, 62_500, 32), 1500).unwrap();
        assert_eq!(
            w,
            DcWindow {
                rx_us: 65_774,
                sleep_us: 56_868
            }
        );
        assert_eq!(dc_off_pct(&w, 1500), 45);
    }

    #[test]
    fn dc_sf8_with_tcxo() {
        // sleep 51868; rx (188416-51868+1)/2 = 68274; off 5186800/126642.
        let w = dc_window(&dc_cfg(8, 62_500, 32), 6500).unwrap();
        assert_eq!(
            w,
            DcWindow {
                rx_us: 68_274,
                sleep_us: 51_868
            }
        );
        assert_eq!(dc_off_pct(&w, 6500), 40);
    }

    #[test]
    fn dc_none_cases() {
        // SF9+ uses P16: 16 <= 2*8+1.
        for sf in 9..=12 {
            assert_eq!(dc_window(&dc_cfg(sf, 62_500, 16), 1500), None);
        }
        assert_eq!(dc_window(&dc_cfg(8, 0, 32), 1500), None);
        // SF7 deaf budget 29184 us: viable only if wake + 2000 < 29184.
        assert!(dc_window(&dc_cfg(7, 62_500, 32), 27_183).is_some());
        assert_eq!(dc_window(&dc_cfg(7, 62_500, 32), 27_184), None);
        assert_eq!(dc_window(&dc_cfg(7, 62_500, 32), u32::MAX), None);
    }

    #[test]
    fn dc_detect_symbols_by_sf() {
        assert_eq!(dc_detect_symbols(5), 12);
        assert_eq!(dc_detect_symbols(6), 12);
        assert_eq!(dc_detect_symbols(7), 8);
        assert_eq!(dc_detect_symbols(12), 8);
    }

    #[test]
    fn dc_watchdog() {
        // grace(8, 62.5k, 32) = 164 ms -> 328.
        assert_eq!(dc_watchdog_ms(&dc_cfg(8, 62_500, 32)), 328);
        // grace(7, 125k, 8) = 16 ms -> floor 250.
        assert_eq!(dc_watchdog_ms(&dc_cfg(7, 125_000, 8)), 250);
        assert_eq!(dc_watchdog_ms(&dc_cfg(8, 0, 32)), 2000);
    }

    #[test]
    fn dc_off_pct_zero_total() {
        assert_eq!(
            dc_off_pct(
                &DcWindow {
                    rx_us: 0,
                    sleep_us: 0
                },
                0
            ),
            0
        );
    }
}
