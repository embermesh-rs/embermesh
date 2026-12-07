//! Tests of the BME680 decoding and integer compensation.
//!
//! There is no hardware and no Bosch-produced vector set here, so the
//! integer path is checked against an independent test-only transcription of
//! Bosch's floating-point path (`BME68X_USE_FPU`), plus values derived by
//! hand from the formulas.

extern crate std;

use std::vec::Vec;

use super::*;

/// A hand-made calibration in the range real parts report. Its register
/// image is `CALIB_BYTES`, and `parse_calib` must give exactly `CALIB`.
const CALIB: Calib = Calib {
    par_t1: 26148,
    par_t2: 26371,
    par_t3: 3,
    par_p1: 36634,
    par_p2: -10367,
    par_p3: 88,
    par_p4: 6684,
    par_p5: -120,
    par_p6: 30,
    par_p7: 54,
    par_p8: -2875,
    par_p9: -2360,
    par_p10: 30,
    par_h1: 780,
    par_h2: 1013,
    par_h3: 0,
    par_h4: 45,
    par_h5: 20,
    par_h6: 120,
    par_h7: -100,
    par_gh1: -21,
    par_gh2: -10421,
    par_gh3: 18,
    res_heat_range: 1,
    res_heat_val: 40,
    range_sw_err: -2,
};

/// Register image of `CALIB`, packed by hand from the `BME68X_IDX_*` table.
/// Unused bytes hold 0xAA so a wrong offset shows up.
const C1: [u8; 23] = [
    0x03, 0x67, // 0, 1: T2 = 0x6703 = 26371
    0x03, // 2: T3
    0xAA, // 3: unused
    0x1A, 0x8F, // 4, 5: P1 = 0x8F1A = 36634
    0x81, 0xD7, // 6, 7: P2 = 0xD781 = -10367
    0x58, // 8: P3 = 88
    0xAA, // 9: unused
    0x1C, 0x1A, // 10, 11: P4 = 0x1A1C = 6684
    0x88, 0xFF, // 12, 13: P5 = 0xFF88 = -120
    0x36, // 14: P7 = 54
    0x1E, // 15: P6 = 30
    0xAA, 0xAA, // 16, 17: unused
    0xC5, 0xF4, // 18, 19: P8 = 0xF4C5 = -2875
    0xC8, 0xF6, // 20, 21: P9 = 0xF6C8 = -2360
    0x1E, // 22: P10 = 30
];
const C2: [u8; 14] = [
    0x3F, // 23: H2 MSB
    0x5C, // 24: H2 low nibble (high half) = 5, H1 low nibble (low half) = 0xC
    0x30, // 25: H1 MSB -> H1 = 0x30C = 780, H2 = 0x3F5 = 1013
    0x00, // 26: H3
    0x2D, // 27: H4 = 45
    0x14, // 28: H5 = 20
    0x78, // 29: H6 = 120
    0x9C, // 30: H7 = -100
    0x24, 0x66, // 31, 32: T1 = 0x6624 = 26148
    0x4B, 0xD7, // 33, 34: GH2 = 0xD74B = -10421
    0xEB, // 35: GH1 = -21
    0x12, // 36: GH3 = 18
];
const C3: [u8; 5] = [
    0x28, // 37: res_heat_val = 40
    0xAA, // 38: unused
    0xD6, // 39: res_heat_range = (0xD6 & 0x30) / 16 = 1
    0xAA, // 40: unused
    0xE5, // 41: range_sw_err = (int8)(0xE0) / 16 = -32 / 16 = -2
];

/// Test-only transcription of the `BME68X_USE_FPU` path of `bme68x.c`, in
/// `f32` as in the C code.
mod fpu {
    use super::Calib;

    pub fn temperature(temp_adc: u32, c: &Calib) -> (f32, f32) {
        let adc = temp_adc as f32;
        let t1 = f32::from(c.par_t1);
        let var1 = ((adc / 16384.0) - (t1 / 1024.0)) * f32::from(c.par_t2);
        let var2 = ((adc / 131072.0) - (t1 / 8192.0))
            * ((adc / 131072.0) - (t1 / 8192.0))
            * (f32::from(c.par_t3) * 16.0);
        let t_fine = var1 + var2;
        (t_fine / 5120.0, t_fine)
    }

    pub fn pressure(pres_adc: u32, t_fine: f32, c: &Calib) -> f32 {
        let mut var1 = (t_fine / 2.0) - 64000.0;
        let mut var2 = var1 * var1 * (f32::from(c.par_p6) / 131072.0);
        var2 += var1 * f32::from(c.par_p5) * 2.0;
        var2 = (var2 / 4.0) + (f32::from(c.par_p4) * 65536.0);
        var1 = ((f32::from(c.par_p3) * var1 * var1 / 16384.0) + (f32::from(c.par_p2) * var1))
            / 524288.0;
        var1 = (1.0 + (var1 / 32768.0)) * f32::from(c.par_p1);
        let mut calc_pres = 1048576.0 - pres_adc as f32;
        if var1 as i32 != 0 {
            calc_pres = ((calc_pres - (var2 / 4096.0)) * 6250.0) / var1;
            let var1 = (f32::from(c.par_p9) * calc_pres * calc_pres) / 2147483648.0;
            let var2 = calc_pres * (f32::from(c.par_p8) / 32768.0);
            let var3 = (calc_pres / 256.0)
                * (calc_pres / 256.0)
                * (calc_pres / 256.0)
                * (f32::from(c.par_p10) / 131072.0);
            calc_pres + (var1 + var2 + var3 + (f32::from(c.par_p7) * 128.0)) / 16.0
        } else {
            0.0
        }
    }

    pub fn humidity(hum_adc: u16, t_fine: f32, c: &Calib) -> f32 {
        let temp_comp = t_fine / 5120.0;
        let var1 = f32::from(hum_adc)
            - ((f32::from(c.par_h1) * 16.0) + ((f32::from(c.par_h3) / 2.0) * temp_comp));
        let var2 = var1
            * ((f32::from(c.par_h2) / 262144.0)
                * (1.0
                    + ((f32::from(c.par_h4) / 16384.0) * temp_comp)
                    + ((f32::from(c.par_h5) / 1048576.0) * temp_comp * temp_comp)));
        let var3 = f32::from(c.par_h6) / 16384.0;
        let var4 = f32::from(c.par_h7) / 2097152.0;
        let h = var2 + ((var3 + (var4 * temp_comp)) * var2 * var2);
        h.clamp(0.0, 100.0)
    }

    pub fn gas_low(adc: u16, range: u8, c: &Calib) -> f32 {
        const K1: [f32; 16] = [
            0.0, 0.0, 0.0, 0.0, 0.0, -1.0, 0.0, -0.8, 0.0, 0.0, -0.2, -0.5, 0.0, -1.0, 0.0, 0.0,
        ];
        const K2: [f32; 16] = [
            0.0, 0.0, 0.0, 0.0, 0.1, 0.7, 0.0, -0.8, -0.1, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0,
        ];
        let r = usize::from(range);
        let gas_res_f = f32::from(adc);
        let gas_range_f = (1u32 << range) as f32;
        let var1 = 1340.0 + 5.0 * f32::from(c.range_sw_err);
        let var2 = var1 * (1.0 + K1[r] / 100.0);
        let var3 = 1.0 + K2[r] / 100.0;
        1.0 / (var3 * 0.000000125 * gas_range_f * (((gas_res_f - 512.0) / var2) + 1.0))
    }

    pub fn gas_high(adc: u16, range: u8) -> f32 {
        let var1 = 262144u32 >> range;
        let var2 = 4096 + (i32::from(adc) - 512) * 3;
        1000000.0 * var1 as f32 / var2 as f32
    }

    /// The value before the C `(uint8_t)` cast.
    pub fn res_heat_unrounded(temp: u16, amb: i8, c: &Calib) -> f32 {
        let temp = f32::from(temp.min(400));
        let var1 = (f32::from(c.par_gh1) / 16.0) + 49.0;
        let var2 = ((f32::from(c.par_gh2) / 32768.0) * 0.0005) + 0.00235;
        let var3 = f32::from(c.par_gh3) / 1024.0;
        let var4 = var1 * (1.0 + (var2 * temp));
        let var5 = var4 + (var3 * f32::from(amb));
        3.4 * ((var5
            * (4.0 / (4.0 + f32::from(c.res_heat_range)))
            * (1.0 / (1.0 + (f32::from(c.res_heat_val) * 0.002))))
            - 25.0)
    }
}

// ---- register decoding ----------------------------------------------------

#[test]
fn parse_calib_hand_packed() {
    assert_eq!(parse_calib(&C1, &C2, &C3), CALIB);
}

#[test]
fn parse_calib_signed_and_nibble_edges() {
    let mut c1 = [0u8; 23];
    let mut c2 = [0u8; 14];
    let mut c3 = [0u8; 5];
    c1[0] = 0x00; // T2 = 0x8000 = i16::MIN
    c1[1] = 0x80;
    c1[2] = 0xFF; // T3 = -1
    c1[22] = 0xFF; // P10 is unsigned: 255
    c2[0] = 0xFF; // H2 MSB
    c2[1] = 0xA5; // H2 low = 0xA, H1 low = 0x5
    c2[2] = 0xFF; // H1 MSB
    c2[6] = 0xFF; // H6 is unsigned: 255
    c2[8] = 0xFF; // T1 is unsigned: 0xFFFF
    c2[9] = 0xFF;
    c3[0] = 0x80; // res_heat_val = -128
    c3[2] = 0xFF; // res_heat_range = 3, upper/lower bits ignored
    c3[4] = 0x8F; // range_sw_err = -128 / 16 = -8, low nibble ignored
    let c = parse_calib(&c1, &c2, &c3);
    assert_eq!(c.par_t2, i16::MIN);
    assert_eq!(c.par_t3, -1);
    assert_eq!(c.par_p10, 255);
    assert_eq!(c.par_h1, 0xFF5);
    assert_eq!(c.par_h2, 0xFFA);
    assert_eq!(c.par_h6, 255);
    assert_eq!(c.par_t1, 0xFFFF);
    assert_eq!(c.res_heat_val, -128);
    assert_eq!(c.res_heat_range, 3);
    assert_eq!(c.range_sw_err, -8);

    // range_sw_err: 0x70 -> 7, 0x90 -> -112 / 16 = -7, 0x0F -> 0.
    for (byte, want) in [(0x70u8, 7i8), (0x90, -7), (0x0F, 0), (0xF0, -1)] {
        c3[4] = byte;
        assert_eq!(parse_calib(&c1, &c2, &c3).range_sw_err, want, "{byte:#x}");
    }
}

/// A field with distinct low (BME680) and high (BME688) gas registers.
const FIELD: [u8; 17] = [
    0x80, // status: new_data, gas index 0
    0x00, // meas_index
    0x51, 0x2C, 0x70, // pressure -> 0x512C7
    0x79, 0xA0, 0x30, // temperature -> 0x79A03
    0x66, 0x2B, // humidity -> 0x662B
    0xAA, 0xAA, 0xAA, // 10..12 unused
    0x9C, 0xB5, // low gas: adc 0x9C*4 | 0xB5>>6 = 626, range 5, valid, stable
    0x41, 0x6A, // high gas: adc 0x41*4 | 0x6A>>6 = 261, range 10, valid, not stable
];

#[test]
fn parse_field_low_variant() {
    let f = parse_field(&FIELD, Variant::Bme680);
    assert_eq!(
        f,
        RawField {
            new_data: true,
            temp_adc: 0x79A03,
            pres_adc: 0x512C7,
            hum_adc: 0x662B,
            gas_adc: 626,
            gas_range: 5,
            gas_valid: true,
            heat_stab: true,
        }
    );
}

#[test]
fn parse_field_high_variant() {
    let f = parse_field(&FIELD, Variant::Bme688);
    assert_eq!(f.gas_adc, 261);
    assert_eq!(f.gas_range, 10);
    assert!(f.gas_valid);
    assert!(!f.heat_stab);
    assert_eq!(f.temp_adc, 0x79A03);
}

#[test]
fn parse_field_extremes() {
    let f = parse_field(&[0xFF; 17], Variant::Bme680);
    assert_eq!(f.temp_adc, 0xFFFFF);
    assert_eq!(f.pres_adc, 0xFFFFF);
    assert_eq!(f.hum_adc, 0xFFFF);
    assert_eq!(f.gas_adc, 1023);
    assert_eq!(f.gas_range, 15);
    let f = parse_field(&[0x7F; 17], Variant::Bme688);
    assert!(!f.new_data);
    assert_eq!(
        f,
        RawField {
            new_data: false,
            temp_adc: 0x7F7F7,
            pres_adc: 0x7F7F7,
            hum_adc: 0x7F7F,
            gas_adc: 0x7F * 4 + 1,
            gas_range: 0xF,
            gas_valid: true,
            heat_stab: true,
        }
    );
    assert_eq!(parse_field(&[0; 17], Variant::Bme680), RawField::default());
}

// ---- timing values --------------------------------------------------------

#[test]
fn gas_wait_values() {
    // calc_gas_wait: while dur > 63 { dur /= 4; factor += 1 }; dur + 64 * factor.
    assert_eq!(calc_gas_wait(0), 0);
    assert_eq!(calc_gas_wait(63), 63); // no division
    assert_eq!(calc_gas_wait(64), 64 + 16); // 64 / 4 = 16, factor 1
    assert_eq!(calc_gas_wait(100), 0x59); // 100 / 4 = 25, factor 1: 25 + 64 = 89
    assert_eq!(calc_gas_wait(150), 0x65); // 150 / 4 = 37, factor 1: 37 + 64 = 101
    // 4031 / 4 = 1007, / 4 = 251, / 4 = 62, factor 3: 62 + 192 = 254.
    assert_eq!(calc_gas_wait(4031), 254);
    assert_eq!(calc_gas_wait(4032), 0xFF);
    assert_eq!(calc_gas_wait(u16::MAX), 0xFF);
    for ms in 0..=u16::MAX {
        let _ = calc_gas_wait(ms);
    }
}

#[test]
fn meas_dur_values() {
    // Forced mode, T x2 (2 cycles), P x16 (16), H x1 (1): 19 * 1963 = 37297,
    // + 477 * 4 = 1908 (switching), + 477 * 5 = 2385 (gas), + 1000 (wake-up).
    assert_eq!(
        meas_dur_us(OS_2X, OS_16X, OS_1X),
        37297 + 1908 + 2385 + 1000
    );
    assert_eq!(meas_dur_us(OS_2X, OS_16X, OS_1X), 42590);
    // Everything skipped: only the fixed parts.
    assert_eq!(meas_dur_us(0, 0, 0), 1908 + 2385 + 1000);
    // Codes above x16 are clamped like Bosch's boundary_check.
    assert_eq!(meas_dur_us(200, 6, 5), 48 * 1963 + 1908 + 2385 + 1000);
}

// ---- spot values --------------------------------------------------------

#[test]
fn gas_high_spot_values() {
    // var1 = 262144 >> range; var2 = 4096 + 3 * (adc - 512);
    // result = (10000 * var1 / var2) * 100.
    assert_eq!(calc_gas_resistance_high(512, 0), 64_000_000); // 2621440000 / 4096 = 640000
    assert_eq!(calc_gas_resistance_high(512, 4), 4_000_000); // 163840000 / 4096 = 40000
    assert_eq!(calc_gas_resistance_high(0, 0), 102_400_000); // 2621440000 / 2560 = 1024000
    assert_eq!(calc_gas_resistance_high(1023, 15), 1_400); // 80000 / 5629 = 14
    assert_eq!(calc_gas_resistance_high(1023, 0), 46_570_200); // 2621440000 / 5629 = 465702
}

#[test]
fn temperature_at_t1_reference() {
    // With temp_adc = T1 << 4, var1 = (T1 << 1) - (T1 << 1) = 0, so t_fine = 0
    // and T = (0 * 5 + 128) >> 8 = 0.
    let (t, t_fine) = calc_temperature(u32::from(CALIB.par_t1) << 4, &CALIB);
    assert_eq!((t, t_fine), (0, 0));
}

// ---- cross-checks against the float transcription ------------------------

fn temp_grid() -> impl Iterator<Item = u32> {
    // From well below -40 °C to well above 85 °C for this calibration.
    (300_000..=700_000).step_by(997)
}

#[test]
fn temperature_matches_float() {
    let mut n = 0;
    for adc in temp_grid() {
        let (t, _) = calc_temperature(adc, &CALIB);
        let (tf, _) = fpu::temperature(adc, &CALIB);
        if !(-40.0..=85.0).contains(&tf) {
            continue;
        }
        n += 1;
        let ti = f32::from(t) / 100.0;
        assert!((ti - tf).abs() <= 0.02, "adc {adc}: int {ti} float {tf}");
    }
    assert!(n > 100, "grid covered only {n} points in range");
}

#[test]
fn temperature_inverse_25c() {
    // Find the temp_adc whose float temperature is closest to 25.00 °C
    // (the float formula increases with temp_adc for T2 > 0).
    let (mut lo, mut hi) = (0u32, 0xFFFFF);
    while hi - lo > 1 {
        let mid = (lo + hi) / 2;
        if fpu::temperature(mid, &CALIB).0 < 25.0 {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    let best = [lo, hi]
        .into_iter()
        .min_by(|&a, &b| {
            let da = (fpu::temperature(a, &CALIB).0 - 25.0).abs();
            let db = (fpu::temperature(b, &CALIB).0 - 25.0).abs();
            da.total_cmp(&db)
        })
        .unwrap();
    assert!((fpu::temperature(best, &CALIB).0 - 25.0).abs() < 0.001);
    let (t, _) = calc_temperature(best, &CALIB);
    assert!((2499..=2501).contains(&t), "adc {best}: {t}");
}

#[test]
fn pressure_matches_float() {
    let mut n = 0;
    for t_adc in [380_000u32, 440_000, 498_000, 560_000, 620_000] {
        let (_, t_fine) = calc_temperature(t_adc, &CALIB);
        let (tf, t_fine_f) = fpu::temperature(t_adc, &CALIB);
        assert!((-40.0..=85.0).contains(&tf), "{tf}");
        for p_adc in (0..=0xFFFFF).step_by(1009) {
            let pf = fpu::pressure(p_adc, t_fine_f, &CALIB);
            if !(30_000.0..=110_000.0).contains(&pf) {
                continue;
            }
            n += 1;
            let pi = calc_pressure(p_adc, t_fine, &CALIB) as f32;
            assert!(
                (pi - pf).abs() <= 100.0,
                "T {tf} p_adc {p_adc}: int {pi} float {pf}"
            );
        }
    }
    assert!(n > 500, "grid covered only {n} points in range");
}

#[test]
fn pressure_above_1065_hpa_does_not_overflow() {
    // Bosch's 32-bit cube term overflows here ((p >> 8)^3 * 30 >= 2^31):
    // the C code gives 107806 Pa, the float path 109860 Pa.
    let (_, t_fine) = calc_temperature(380_000, &CALIB);
    let (_, t_fine_f) = fpu::temperature(380_000, &CALIB);
    let pi = calc_pressure(258_304, t_fine, &CALIB);
    let pf = fpu::pressure(258_304, t_fine_f, &CALIB);
    assert!(pi > 109_000 && (pi as f32 - pf).abs() <= 100.0, "{pi} {pf}");
}

#[test]
fn humidity_matches_float() {
    let mut inside = 0;
    for t_adc in [380_000u32, 440_000, 498_000, 560_000, 620_000] {
        let (_, t_fine) = calc_temperature(t_adc, &CALIB);
        let (_, t_fine_f) = fpu::temperature(t_adc, &CALIB);
        let mut clamped_high = 0;
        for h_adc in (0..=u16::MAX).step_by(97) {
            let hf = fpu::humidity(h_adc, t_fine_f, &CALIB);
            let hi = calc_humidity(h_adc, t_fine, &CALIB) as f32 / 1000.0;
            if hf < 100.0 {
                if hf > 0.0 {
                    inside += 1;
                }
                assert!(
                    (hi - hf).abs() <= 0.5,
                    "T adc {t_adc} h_adc {h_adc}: int {hi} float {hf}"
                );
            } else if clamped_high < 50 {
                // Just above saturation both clamp to 100 %. Far above it
                // (around 180 % unclamped, a raw value no real sensor gives)
                // Bosch's 32-bit `var5` overflows and the integer result is
                // meaningless, though still in 0..=100 %; that region is not
                // compared.
                clamped_high += 1;
                assert_eq!(hi, 100.0, "T adc {t_adc} h_adc {h_adc}: int {hi}");
            }
        }
        assert_eq!(clamped_high, 50);
    }
    assert!(
        inside > 500,
        "grid covered only {inside} points strictly inside 0..100 %"
    );
}

#[test]
fn gas_low_matches_float() {
    let calibs = [
        CALIB,
        Calib {
            range_sw_err: -8,
            ..CALIB
        },
        Calib {
            range_sw_err: 7,
            ..CALIB
        },
        Calib {
            range_sw_err: 0,
            ..CALIB
        },
    ];
    for c in &calibs {
        for range in 0..16u8 {
            for adc in 0..1024u16 {
                let gi = calc_gas_resistance_low(adc, range, c) as f32;
                let gf = fpu::gas_low(adc, range, c);
                let rel = ((gi - gf) / gf).abs();
                assert!(
                    rel <= 0.02,
                    "sw_err {} range {range} adc {adc}: int {gi} float {gf}",
                    c.range_sw_err
                );
            }
        }
    }
}

#[test]
fn gas_high_matches_float() {
    for range in 0..16u8 {
        for adc in 0..1024u16 {
            let gi = calc_gas_resistance_high(adc, range) as f32;
            let gf = fpu::gas_high(adc, range);
            // The integer path truncates 10000 * var1 / var2 before scaling by
            // 100, so the error is below 100 Ω plus 2 %.
            assert!(
                (gi - gf).abs() <= 100.0 + 0.02 * gf,
                "range {range} adc {adc}: {gi} {gf}"
            );
        }
    }
}

#[test]
fn res_heat_matches_float() {
    let calibs = [
        CALIB,
        Calib {
            res_heat_range: 0,
            res_heat_val: -30,
            ..CALIB
        },
        Calib {
            res_heat_range: 3,
            res_heat_val: 100,
            par_gh1: 20,
            ..CALIB
        },
        Calib {
            par_gh2: -14000,
            par_gh3: -10,
            ..CALIB
        },
    ];
    let mut n = 0;
    for c in &calibs {
        for target in (150..=450u16).step_by(5) {
            // At 0 °C ambient both paths drop the ambient term, so they must
            // agree to within the rounding (integer) versus truncation (C
            // float cast) difference.
            let f = fpu::res_heat_unrounded(target, 0, c);
            if !(0.0..256.0).contains(&f) {
                continue;
            }
            n += 1;
            let rf = f as i32;
            let ri = i32::from(calc_res_heat(target, 0, c));
            assert!((ri - rf).abs() <= 1, "target {target}: int {ri} float {f}");
            // Bosch's integer ambient term (amb * gh3 / 1000) * 256 is at most
            // 16 * 256 = 4096 in var3, which moves var4 / var5 (var5 >= 48768)
            // by at most 4096 / 4 / 48768 < 0.03 and the result by under 0.01
            // before rounding: within ±1 of the 0 °C value.
            for amb in [-20i8, 10, 25, 40, i8::MIN, i8::MAX] {
                let ra = i32::from(calc_res_heat(target, amb, c));
                assert!(
                    (ra - ri).abs() <= 1,
                    "target {target} amb {amb}: {ra} vs {ri}"
                );
            }
        }
    }
    assert!(n > 100, "only {n} points in range");
}

#[test]
fn res_heat_ambient_term_is_bosch_integer() {
    // With par_gh3 = 18 and 25 °C, amb * gh3 / 1000 = 450 / 1000 = 0 in
    // integer arithmetic: the integer set point equals the 0 °C one, while
    // the float path is about 3.4 * 18 * 25 / 1024 * 4/5 / 1.08 ~ 1.1 higher.
    assert_eq!(
        calc_res_heat(320, 25, &CALIB),
        calc_res_heat(320, 0, &CALIB)
    );
    let f25 = fpu::res_heat_unrounded(320, 25, &CALIB);
    let f0 = fpu::res_heat_unrounded(320, 0, &CALIB);
    assert!((f25 - f0 - 1.1).abs() < 0.1, "{f25} {f0}");
}

#[test]
fn res_heat_caps_target_at_400() {
    assert_eq!(
        calc_res_heat(400, 25, &CALIB),
        calc_res_heat(401, 25, &CALIB)
    );
    assert_eq!(
        calc_res_heat(400, 25, &CALIB),
        calc_res_heat(u16::MAX, 25, &CALIB)
    );
}

#[test]
fn compensate_room_conditions() {
    let raw = RawField {
        new_data: true,
        temp_adc: 498_000,
        pres_adc: 360_000,
        hum_adc: 25_000,
        gas_adc: 600,
        gas_range: 5,
        gas_valid: true,
        heat_stab: true,
    };
    let r = compensate(&raw, &CALIB, Variant::Bme680);
    let (tf, t_fine_f) = fpu::temperature(raw.temp_adc, &CALIB);
    assert!((r.temperature_c - tf).abs() <= 0.02);
    // The hand-made calibration is plausible: room temperature here.
    assert!((15.0..35.0).contains(&r.temperature_c), "{r:?}");
    let pf = fpu::pressure(raw.pres_adc, t_fine_f, &CALIB);
    assert!((r.pressure_pa as f32 - pf).abs() <= 100.0);
    let hf = fpu::humidity(raw.hum_adc, t_fine_f, &CALIB);
    assert!((r.humidity_pct - hf).abs() <= 0.5);
    assert_eq!(r.gas_ohm, Some(calc_gas_resistance_low(600, 5, &CALIB)));

    let r = compensate(&raw, &CALIB, Variant::Bme688);
    assert_eq!(r.gas_ohm, Some(calc_gas_resistance_high(600, 5)));
}

#[test]
fn gas_needs_valid_and_stable() {
    let base = RawField {
        gas_adc: 600,
        gas_range: 5,
        ..RawField::default()
    };
    for (valid, stab) in [(false, false), (true, false), (false, true)] {
        let raw = RawField {
            gas_valid: valid,
            heat_stab: stab,
            ..base
        };
        for v in [Variant::Bme680, Variant::Bme688] {
            assert_eq!(
                compensate(&raw, &CALIB, v).gas_ohm,
                None,
                "{valid} {stab} {v:?}"
            );
        }
    }
}

// ---- no panic on any input -----------------------------------------------

/// A small deterministic generator for the sweep (no external crates).
struct Lcg(u64);
impl Lcg {
    fn next(&mut self) -> u8 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (self.0 >> 56) as u8
    }
}

fn extreme_calibs() -> Vec<Calib> {
    let mut out = Vec::new();
    for b in [0x00u8, 0xFF, 0x80, 0x7F, 0x01] {
        out.push(parse_calib(&[b; 23], &[b; 14], &[b; 5]));
    }
    let mut rng = Lcg(1);
    for _ in 0..40 {
        let mut c1 = [0u8; 23];
        let mut c2 = [0u8; 14];
        let mut c3 = [0u8; 5];
        c1.iter_mut()
            .chain(&mut c2)
            .chain(&mut c3)
            .for_each(|x| *x = rng.next());
        out.push(parse_calib(&c1, &c2, &c3));
    }
    // Fields set directly, beyond what the register layout can produce.
    let max = Calib {
        par_h1: u16::MAX,
        par_h2: u16::MAX,
        par_h3: i8::MAX,
        par_h4: i8::MAX,
        par_h5: i8::MAX,
        par_h6: u8::MAX,
        par_h7: i8::MAX,
        par_gh1: i8::MAX,
        par_gh2: i16::MAX,
        par_gh3: i8::MAX,
        par_t1: u16::MAX,
        par_t2: i16::MAX,
        par_t3: i8::MAX,
        par_p1: u16::MAX,
        par_p2: i16::MAX,
        par_p3: i8::MAX,
        par_p4: i16::MAX,
        par_p5: i16::MAX,
        par_p6: i8::MAX,
        par_p7: i8::MAX,
        par_p8: i16::MAX,
        par_p9: i16::MAX,
        par_p10: u8::MAX,
        res_heat_range: u8::MAX,
        res_heat_val: i8::MAX,
        range_sw_err: i8::MAX,
    };
    let min = Calib {
        par_h1: 0,
        par_h2: 0,
        par_h3: i8::MIN,
        par_h4: i8::MIN,
        par_h5: i8::MIN,
        par_h6: 0,
        par_h7: i8::MIN,
        par_gh1: i8::MIN,
        par_gh2: i16::MIN,
        par_gh3: i8::MIN,
        par_t1: 0,
        par_t2: i16::MIN,
        par_t3: i8::MIN,
        par_p1: 0,
        par_p2: i16::MIN,
        par_p3: i8::MIN,
        par_p4: i16::MIN,
        par_p5: i16::MIN,
        par_p6: i8::MIN,
        par_p7: i8::MIN,
        par_p8: i16::MIN,
        par_p9: i16::MIN,
        par_p10: 0,
        res_heat_range: 0,
        res_heat_val: i8::MIN,
        range_sw_err: i8::MIN,
    };
    out.extend([max, min, Calib::default(), CALIB]);
    out
}

#[test]
fn no_panic_sweep() {
    let adc32 = [
        0u32,
        1,
        0x7FFFF,
        0x80000,
        0xFFFFF,
        0x10_0000,
        0x7FFF_FFFF,
        0x8000_0000,
        u32::MAX,
    ];
    let adc16 = [0u16, 1, 511, 512, 513, 1023, 1024, 0x7FFF, 0x8000, u16::MAX];
    let t_fines = [i32::MIN, -1_000_000, -1, 0, 1, 128_000, 1_000_000, i32::MAX];
    for c in &extreme_calibs() {
        for &a in &adc32 {
            let (_, t_fine) = calc_temperature(a, c);
            let _ = calc_pressure(a, t_fine, c);
            for &tf in &t_fines {
                let _ = calc_pressure(a, tf, c);
            }
        }
        for &h in &adc16 {
            for &tf in &t_fines {
                let rh = calc_humidity(h, tf, c);
                assert!(rh <= 100_000);
            }
            for range in [0u8, 1, 7, 15, 16, 0x80, 0xFF] {
                let _ = calc_gas_resistance_low(h, range, c);
                let _ = calc_gas_resistance_high(h, range);
            }
        }
        for target in [0u16, 1, 200, 320, 400, 401, u16::MAX] {
            for amb in [i8::MIN, -1, 0, 25, i8::MAX] {
                let _ = calc_res_heat(target, amb, c);
            }
        }
    }
    // Random fields through parse_field and compensate.
    let calibs = extreme_calibs();
    let mut rng = Lcg(7);
    for i in 0..20_000 {
        let mut buf = [0u8; 17];
        buf.iter_mut().for_each(|x| *x = rng.next());
        let c = &calibs[i % calibs.len()];
        for v in [Variant::Bme680, Variant::Bme688] {
            let r = compensate(&parse_field(&buf, v), c, v);
            assert!((0.0..=100.0).contains(&r.humidity_pct));
        }
    }
}
