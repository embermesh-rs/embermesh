//! Bosch BME680 / BME688 temperature, pressure, humidity and gas sensor.
//!
//! The calibration layout, the field layout and the integer compensation
//! (the non-`BME68X_USE_FPU` path) are transcribed from the Bosch BME68x
//! Sensor API v4.4.8 (`bme68x.c`, `bme68x_defs.h`). Where the C code relies
//! on unchecked `int` arithmetic, this port uses wrapping operations (the
//! two's-complement result the C code produces on every Bosch target), and
//! divisions are guarded, so no input byte can make it panic.
//!
//! Portions transcribed from the Bosch BME68x Sensor API:
//!
//! Copyright (c) 2023 Bosch Sensortec GmbH. All rights reserved.
//!
//! BSD-3-Clause
//!
//! Redistribution and use in source and binary forms, with or without
//! modification, are permitted provided that the following conditions are met:
//!
//! 1. Redistributions of source code must retain the above copyright
//!    notice, this list of conditions and the following disclaimer.
//!
//! 2. Redistributions in binary form must reproduce the above copyright
//!    notice, this list of conditions and the following disclaimer in the
//!    documentation and/or other materials provided with the distribution.
//!
//! 3. Neither the name of the copyright holder nor the names of its
//!    contributors may be used to endorse or promote products derived from
//!    this software without specific prior written permission.
//!
//! THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS
//! "AS IS" AND ANY EXPRESS OR IMPLIED WARRANTIES, INCLUDING, BUT NOT
//! LIMITED TO, THE IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS
//! FOR A PARTICULAR PURPOSE ARE DISCLAIMED. IN NO EVENT SHALL THE
//! COPYRIGHT HOLDER OR CONTRIBUTORS BE LIABLE FOR ANY DIRECT, INDIRECT,
//! INCIDENTAL, SPECIAL, EXEMPLARY, OR CONSEQUENTIAL DAMAGES
//! (INCLUDING, BUT NOT LIMITED TO, PROCUREMENT OF SUBSTITUTE GOODS OR
//! SERVICES; LOSS OF USE, DATA, OR PROFITS; OR BUSINESS INTERRUPTION)
//! HOWEVER CAUSED AND ON ANY THEORY OF LIABILITY, WHETHER IN CONTRACT,
//! STRICT LIABILITY, OR TORT (INCLUDING NEGLIGENCE OR OTHERWISE) ARISING
//! IN ANY WAY OUT OF THE USE OF THIS SOFTWARE, EVEN IF ADVISED OF THE
//! POSSIBILITY OF SUCH DAMAGE.

use embedded_hal_async::delay::DelayNs;
use embedded_hal_async::i2c::I2c;

use crate::Error;

#[cfg(test)]
mod tests;

/// The two possible 7-bit I2C addresses (SDO low, SDO high), in probe order.
pub const ADDRS: [u8; 2] = [0x76, 0x77];
/// The value of the chip ID register for both the BME680 and the BME688.
pub const CHIP_ID: u8 = 0x61;

/// Register addresses.
pub mod reg {
    /// Chip ID.
    pub const CHIP_ID: u8 = 0xD0;
    /// Soft reset (write [`super::SOFT_RESET_CMD`]).
    pub const SOFT_RESET: u8 = 0xE0;
    /// Variant ID (0 = BME680 / low gas, 1 = BME688 / high gas).
    pub const VARIANT_ID: u8 = 0xF0;
    /// First calibration block (23 bytes).
    pub const COEFF1: u8 = 0x8A;
    /// Second calibration block (14 bytes).
    pub const COEFF2: u8 = 0xE1;
    /// Third calibration block (5 bytes).
    pub const COEFF3: u8 = 0x00;
    /// Field 0 data (17 bytes).
    pub const FIELD0: u8 = 0x1D;
    /// Heater resistance set point 0.
    pub const RES_HEAT0: u8 = 0x5A;
    /// Heater duration 0.
    pub const GAS_WAIT0: u8 = 0x64;
    /// Gas control 1: run_gas and nb_conv.
    pub const CTRL_GAS_1: u8 = 0x71;
    /// Humidity oversampling.
    pub const CTRL_HUM: u8 = 0x72;
    /// Temperature and pressure oversampling, and the power mode.
    pub const CTRL_MEAS: u8 = 0x74;
    /// IIR filter.
    pub const CONFIG: u8 = 0x75;
}

/// Value written to [`reg::SOFT_RESET`] to reset the chip.
pub const SOFT_RESET_CMD: u8 = 0xB6;
/// Wait after a soft reset, in µs (`BME68X_PERIOD_RESET`).
pub const RESET_US: u32 = 10_000;
/// Wait between polls of the new-data bit, in µs (`BME68X_PERIOD_POLL`).
pub const POLL_US: u32 = 10_000;
/// Number of field reads before giving up with [`Error::NotReady`].
pub const POLL_TRIES: u8 = 5;

/// Oversampling register code for ×1.
pub const OS_1X: u8 = 1;
/// Oversampling register code for ×2.
pub const OS_2X: u8 = 2;
/// Oversampling register code for ×16.
pub const OS_16X: u8 = 5;

/// Temperature oversampling used by [`Bme680::measure`].
pub const OS_T: u8 = OS_2X;
/// Pressure oversampling used by [`Bme680::measure`].
pub const OS_P: u8 = OS_16X;
/// Humidity oversampling used by [`Bme680::measure`].
pub const OS_H: u8 = OS_1X;
/// Heater target temperature used by [`Bme680::measure`], in °C.
pub const HEATER_TEMP_C: u16 = 320;
/// Heater duration used by [`Bme680::measure`], in ms.
pub const HEATER_MS: u16 = 150;
/// Ambient temperature assumed for the heater set point, in °C.
pub const AMBIENT_C: i8 = 25;

const MODE_SLEEP: u8 = 0;
const MODE_FORCED: u8 = 1;
const NEW_DATA_MSK: u8 = 0x80;
const GAS_RANGE_MSK: u8 = 0x0F;
const GASM_VALID_MSK: u8 = 0x20;
const HEAT_STAB_MSK: u8 = 0x10;
const RUN_GAS_POS: u8 = 4;
const ENABLE_GAS_MEAS_L: u8 = 0x01;
const ENABLE_GAS_MEAS_H: u8 = 0x02;

/// The chip variant, from the variant ID register.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Variant {
    /// BME680: the "low" gas variant (variant ID 0).
    #[default]
    Bme680,
    /// BME688: the "high" gas variant (variant ID 1).
    Bme688,
}

impl Variant {
    /// The variant for a variant ID register value. Bosch treats every value
    /// other than 1 as the low-gas variant, and so does this.
    pub fn from_id(id: u8) -> Self {
        if id == 1 {
            Variant::Bme688
        } else {
            Variant::Bme680
        }
    }

    /// The `run_gas` value for `ctrl_gas_1`, as `bme68x_set_heatr_conf` sets it.
    fn run_gas(self) -> u8 {
        match self {
            Variant::Bme680 => ENABLE_GAS_MEAS_L,
            Variant::Bme688 => ENABLE_GAS_MEAS_H,
        }
    }
}

/// The factory calibration, as `get_calib_data` in `bme68x.c` decodes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
#[allow(missing_docs)] // The fields carry the Bosch names; see the datasheet.
pub struct Calib {
    pub par_h1: u16,
    pub par_h2: u16,
    pub par_h3: i8,
    pub par_h4: i8,
    pub par_h5: i8,
    pub par_h6: u8,
    pub par_h7: i8,
    pub par_gh1: i8,
    pub par_gh2: i16,
    pub par_gh3: i8,
    pub par_t1: u16,
    pub par_t2: i16,
    pub par_t3: i8,
    pub par_p1: u16,
    pub par_p2: i16,
    pub par_p3: i8,
    pub par_p4: i16,
    pub par_p5: i16,
    pub par_p6: i8,
    pub par_p7: i8,
    pub par_p8: i16,
    pub par_p9: i16,
    pub par_p10: u8,
    pub res_heat_range: u8,
    pub res_heat_val: i8,
    pub range_sw_err: i8,
}

/// Decodes the three calibration blocks: `c1` from 0x8A (23 bytes), `c2`
/// from 0xE1 (14 bytes) and `c3` from 0x00 (5 bytes).
///
/// The offsets are Bosch's `BME68X_IDX_*` into the 42-byte concatenation
/// `c1 ++ c2 ++ c3`.
pub fn parse_calib(c1: &[u8; 23], c2: &[u8; 14], c3: &[u8; 5]) -> Calib {
    let mut a = [0u8; 42];
    a[..23].copy_from_slice(c1);
    a[23..37].copy_from_slice(c2);
    a[37..].copy_from_slice(c3);
    let u16_at = |lsb: usize| u16::from_le_bytes([a[lsb], a[lsb + 1]]);
    let i16_at = |lsb: usize| i16::from_le_bytes([a[lsb], a[lsb + 1]]);
    let i8_at = |i: usize| a[i] as i8;
    Calib {
        par_t1: u16_at(31),
        par_t2: i16_at(0),
        par_t3: i8_at(2),
        par_p1: u16_at(4),
        par_p2: i16_at(6),
        par_p3: i8_at(8),
        par_p4: i16_at(10),
        par_p5: i16_at(12),
        par_p6: i8_at(15),
        par_p7: i8_at(14),
        par_p8: i16_at(18),
        par_p9: i16_at(20),
        par_p10: a[22],
        // H1 = MSB (idx 25) << 4 | low nibble of idx 24;
        // H2 = MSB (idx 23) << 4 | high nibble of idx 24.
        par_h1: (u16::from(a[25]) << 4) | u16::from(a[24] & 0x0F),
        par_h2: (u16::from(a[23]) << 4) | u16::from(a[24] >> 4),
        par_h3: i8_at(26),
        par_h4: i8_at(27),
        par_h5: i8_at(28),
        par_h6: a[29],
        par_h7: i8_at(30),
        par_gh1: i8_at(35),
        par_gh2: i16_at(33),
        par_gh3: i8_at(36),
        res_heat_range: (a[39] & 0x30) / 16,
        res_heat_val: i8_at(37),
        // The masked value is a multiple of 16, so this division is exact.
        range_sw_err: ((a[41] & 0xF0) as i8) / 16,
    }
}

/// The raw values of one data field.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct RawField {
    /// The new-data bit of the status byte.
    pub new_data: bool,
    /// 20-bit temperature ADC value.
    pub temp_adc: u32,
    /// 20-bit pressure ADC value.
    pub pres_adc: u32,
    /// 16-bit humidity ADC value.
    pub hum_adc: u16,
    /// 10-bit gas ADC value of the variant's gas register pair.
    pub gas_adc: u16,
    /// 4-bit gas range of the variant's gas register pair.
    pub gas_range: u8,
    /// `gasm_valid` bit of the variant's gas register pair.
    pub gas_valid: bool,
    /// `heat_stab` bit of the variant's gas register pair.
    pub heat_stab: bool,
}

/// Decodes the 17 bytes read from field 0 (0x1D), as `read_field_data` does.
///
/// The BME680 reports gas in bytes 13 and 14, the BME688 in bytes 15 and 16.
pub fn parse_field(buf: &[u8; 17], v: Variant) -> RawField {
    let b = |i: usize| u32::from(buf[i]);
    let (msb, lsb) = match v {
        Variant::Bme680 => (buf[13], buf[14]),
        Variant::Bme688 => (buf[15], buf[16]),
    };
    RawField {
        new_data: buf[0] & NEW_DATA_MSK != 0,
        pres_adc: (b(2) * 4096) | (b(3) * 16) | (b(4) / 16),
        temp_adc: (b(5) * 4096) | (b(6) * 16) | (b(7) / 16),
        hum_adc: u16::from_be_bytes([buf[8], buf[9]]),
        gas_adc: (u16::from(msb) * 4) | (u16::from(lsb) / 64),
        gas_range: lsb & GAS_RANGE_MSK,
        gas_valid: lsb & GASM_VALID_MSK != 0,
        heat_stab: lsb & HEAT_STAB_MSK != 0,
    }
}

/// Temperature compensation. Returns the temperature in 0.01 °C and
/// `t_fine`, which the pressure and humidity compensation need.
pub fn calc_temperature(temp_adc: u32, c: &Calib) -> (i16, i32) {
    // Both terms of var1 fit an i32 without overflow, so i64 arithmetic gives
    // the same value as the C code; the products stay below 2^63.
    let var1: i64 = i64::from((temp_adc as i32) >> 3) - (i64::from(c.par_t1) << 1);
    let var2: i64 = (var1 * i64::from(c.par_t2)) >> 11;
    let var3: i64 = ((var1 >> 1) * (var1 >> 1)) >> 12;
    let var3: i64 = (var3 * (i64::from(c.par_t3) << 4)) >> 14;
    let t_fine = var2.wrapping_add(var3) as i32;
    let calc_temp = (t_fine.wrapping_mul(5).wrapping_add(128) >> 8) as i16;
    (calc_temp, t_fine)
}

/// Pressure compensation, in Pa.
///
/// The `par_p10` cube term is computed in 64 bits, where Bosch's 32-bit
/// code overflows at high pressure (see the comment in the body).
///
/// The Bosch integer code divides by a calibration-derived value without a
/// check; this returns 0 in that case, as Bosch's float path does.
pub fn calc_pressure(pres_adc: u32, t_fine: i32, c: &Calib) -> u32 {
    const PRES_OVF_CHECK: i32 = 0x4000_0000;
    let p1 = i32::from(c.par_p1);
    let p2 = i32::from(c.par_p2);
    let p3 = i32::from(c.par_p3);
    let p4 = i32::from(c.par_p4);
    let p5 = i32::from(c.par_p5);
    let p6 = i32::from(c.par_p6);
    let p7 = i32::from(c.par_p7);
    let p8 = i32::from(c.par_p8);
    let p9 = i32::from(c.par_p9);
    let p10 = i32::from(c.par_p10);

    let mut var1 = (t_fine >> 1).wrapping_sub(64000);
    let sq = (var1 >> 2).wrapping_mul(var1 >> 2);
    let mut var2 = ((sq >> 11).wrapping_mul(p6)) >> 2;
    var2 = var2.wrapping_add(var1.wrapping_mul(p5) << 1);
    var2 = (var2 >> 2).wrapping_add(p4 << 16);
    var1 = (((sq >> 13).wrapping_mul(p3 << 5)) >> 3).wrapping_add(p2.wrapping_mul(var1) >> 1);
    var1 >>= 18;
    var1 = (32768_i32.wrapping_add(var1).wrapping_mul(p1)) >> 15;
    // `1048576 - pres_adc` is unsigned arithmetic in C, then stored in an int.
    let mut pressure_comp = 1_048_576_u32.wrapping_sub(pres_adc) as i32;
    // `(int - int) * (uint32_t)3125` is unsigned multiplication in C.
    pressure_comp = (pressure_comp.wrapping_sub(var2 >> 12) as u32).wrapping_mul(3125) as i32;
    if var1 == 0 {
        return 0;
    }
    pressure_comp = if pressure_comp >= PRES_OVF_CHECK {
        pressure_comp.wrapping_div(var1) << 1
    } else {
        (pressure_comp << 1).wrapping_div(var1)
    };

    let pc3 = pressure_comp >> 3;
    let var1 = p9.wrapping_mul(pc3.wrapping_mul(pc3) >> 13) >> 12;
    let var2 = (pressure_comp >> 2).wrapping_mul(p8) >> 13;
    // Deviation from Bosch: the C code forms this cube in 32-bit `int`, which
    // overflows (undefined behaviour, in practice a sign flip of the term)
    // once `(p >> 8)^3 * par_p10 >= 2^31`, about 1065 hPa for a typical
    // par_p10 of 30, inside the sensor's 300..1100 hPa range. It is computed
    // in 64 bits here; the result is the same wherever the C code does not
    // overflow.
    let pc8 = i64::from(pressure_comp >> 8);
    let var3 = (pc8
        .wrapping_mul(pc8)
        .wrapping_mul(pc8)
        .wrapping_mul(i64::from(p10))
        >> 17) as i32;
    let sum = var1
        .wrapping_add(var2)
        .wrapping_add(var3)
        .wrapping_add(p7 << 7);
    pressure_comp.wrapping_add(sum >> 4) as u32
}

/// Humidity compensation, in 0.001 %RH, clamped to 0..=100000.
pub fn calc_humidity(hum_adc: u16, t_fine: i32, c: &Calib) -> u32 {
    let h1 = i32::from(c.par_h1);
    let h2 = i32::from(c.par_h2);
    let h3 = i32::from(c.par_h3);
    let h4 = i32::from(c.par_h4);
    let h5 = i32::from(c.par_h5);
    let h6 = i32::from(c.par_h6);
    let h7 = i32::from(c.par_h7);

    let temp_scaled = t_fine.wrapping_mul(5).wrapping_add(128) >> 8;
    let var1 =
        (i32::from(hum_adc) - h1 * 16).wrapping_sub((temp_scaled.wrapping_mul(h3) / 100) >> 1);
    let inner = (temp_scaled.wrapping_mul(h4) / 100)
        .wrapping_add((temp_scaled.wrapping_mul(temp_scaled.wrapping_mul(h5) / 100) >> 6) / 100)
        .wrapping_add(1 << 14);
    let var2 = h2.wrapping_mul(inner) >> 10;
    let var3 = var1.wrapping_mul(var2);
    let var4 = h6 << 7;
    let var4 = var4.wrapping_add(temp_scaled.wrapping_mul(h7) / 100) >> 4;
    let var5 = ((var3 >> 14).wrapping_mul(var3 >> 14)) >> 10;
    let var6 = var4.wrapping_mul(var5) >> 1;
    let calc_hum = ((var3.wrapping_add(var6) >> 10).wrapping_mul(1000)) >> 12;
    calc_hum.clamp(0, 100_000) as u32
}

/// `lookup_table1` of `calc_gas_resistance_low`.
const GAS_LOOKUP1: [u32; 16] = [
    2147483647, 2147483647, 2147483647, 2147483647, 2147483647, 2126008810, 2147483647, 2130303777,
    2147483647, 2147483647, 2143188679, 2136746228, 2147483647, 2126008810, 2147483647, 2147483647,
];
/// `lookup_table2` of `calc_gas_resistance_low`.
const GAS_LOOKUP2: [u32; 16] = [
    4096000000, 2048000000, 1024000000, 512000000, 255744255, 127110228, 64000000, 32258064,
    16016016, 8000000, 4000000, 2000000, 1000000, 500000, 250000, 125000,
];

/// Gas resistance of the BME680 (low gas variant), in Ω.
///
/// `range` is masked to its 4 register bits.
pub fn calc_gas_resistance_low(adc: u16, range: u8, c: &Calib) -> u32 {
    let range = usize::from(range & GAS_RANGE_MSK);
    // Magnitudes: (1340 ± 640) * 2^31 < 2^42; 2^32 * 2^26 < 2^58; no overflow.
    let var1: i64 = ((1340 + 5 * i64::from(c.range_sw_err)) * i64::from(GAS_LOOKUP1[range])) >> 16;
    let var2: i64 = ((i64::from(adc) << 15) - 16_777_216) + var1;
    let var3: i64 = (i64::from(GAS_LOOKUP2[range]) * var1) >> 9;
    // var2 > 0 for every input (var1 > 2^25 > 16777216), but guard anyway.
    match (var3 + (var2 >> 1)).checked_div(var2) {
        Some(r) => r as u32,
        None => 0,
    }
}

/// Gas resistance of the BME688 (high gas variant), in Ω.
///
/// `range` is masked to its 4 register bits.
pub fn calc_gas_resistance_high(adc: u16, range: u8) -> u32 {
    let var1: u32 = 262_144 >> (range & GAS_RANGE_MSK);
    // 4096 + 3 * (adc - 512) >= 2560 for every u16 adc.
    let var2: i32 = 4096 + (i32::from(adc) - 512) * 3;
    match (10_000 * var1).checked_div(var2 as u32) {
        Some(r) => r.wrapping_mul(100),
        None => 0,
    }
}

/// Heater resistance register value for a target temperature (capped at
/// 400 °C) at ambient temperature `amb_c`.
///
/// As in Bosch's integer code, the ambient term is
/// `(amb * par_gh3 / 1000) * 256`, about a thousandth of the float path's
/// ambient term in the same units, so the ambient temperature has almost no
/// effect here. The float path differs by roughly `3.4 * par_gh3 * amb /
/// 1024` (about 1 for a typical `par_gh3` of 18 at 25 °C).
pub fn calc_res_heat(target_c: u16, amb_c: i8, c: &Calib) -> u8 {
    let temp = i32::from(target_c.min(400));
    let gh1 = i32::from(c.par_gh1);
    let gh2 = i32::from(c.par_gh2);
    let gh3 = i32::from(c.par_gh3);

    let var1 = ((i32::from(amb_c) * gh3) / 1000) * 256;
    // Bounded: (154009 + 32767) * 400 * 5 < 2^29; (127 + 784) * 7e5 < 2^30.
    let var2 = (gh1 + 784) * (((((gh2 + 154_009) * temp * 5) / 100) + 3_276_800) / 10);
    let var3 = var1 + var2 / 2;
    let var4 = var3 / (i32::from(c.res_heat_range) + 4);
    let var5 = 131 * i32::from(c.res_heat_val) + 65536;
    let Some(q) = var4.checked_div(var5) else {
        return 0;
    };
    let heatr_res_x100 = (q - 250) * 34;
    ((heatr_res_x100 + 50) / 100) as u8
}

/// Heater duration register value for `ms` milliseconds (`calc_gas_wait`):
/// a 6-bit value times a factor 1, 4, 16 or 64, saturating at 0xFF.
pub fn calc_gas_wait(ms: u16) -> u8 {
    if ms >= 0xFC0 {
        return 0xFF;
    }
    let mut dur = ms;
    let mut factor = 0u8;
    while dur > 0x3F {
        dur /= 4;
        factor += 1;
    }
    // dur <= 63 and factor <= 3 here (ms < 4032), so this is at most 255.
    dur as u8 + factor * 64
}

/// TPH plus gas measurement duration in µs for the given oversampling
/// register codes (0 = skipped, 1 = ×1 ... 5 = ×16; larger codes count as
/// ×16), as `bme68x_get_meas_dur` computes it for forced mode. This
/// includes the 1 ms wake-up, but not the heater duration.
pub fn meas_dur_us(os_t: u8, os_p: u8, os_h: u8) -> u32 {
    const CYCLES: [u32; 6] = [0, 1, 2, 4, 8, 16];
    let cycles = |os: u8| CYCLES[usize::from(os.min(OS_16X))];
    let meas_cycles = cycles(os_t) + cycles(os_p) + cycles(os_h);
    meas_cycles * 1963 // TPH measurement
        + 477 * 4 // TPH switching
        + 477 * 5 // gas measurement
        + 1000 // wake-up (not in parallel mode)
}

/// One compensated measurement.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Bme680Reading {
    /// Temperature in °C (0.01 °C resolution).
    pub temperature_c: f32,
    /// Relative humidity in % (0.001 % resolution), 0 to 100.
    pub humidity_pct: f32,
    /// Pressure in Pa.
    pub pressure_pa: u32,
    /// Gas resistance in Ω, when the gas measurement is valid and the heater
    /// reached its set point.
    pub gas_ohm: Option<u32>,
}

/// Compensates a raw field with the integer Bosch formulas.
pub fn compensate(raw: &RawField, c: &Calib, v: Variant) -> Bme680Reading {
    let (t, t_fine) = calc_temperature(raw.temp_adc, c);
    let gas_ohm = (raw.gas_valid && raw.heat_stab).then(|| match v {
        Variant::Bme680 => calc_gas_resistance_low(raw.gas_adc, raw.gas_range, c),
        Variant::Bme688 => calc_gas_resistance_high(raw.gas_adc, raw.gas_range),
    });
    Bme680Reading {
        temperature_c: f32::from(t) / 100.0,
        humidity_pct: calc_humidity(raw.hum_adc, t_fine, c) as f32 / 1000.0,
        pressure_pa: calc_pressure(raw.pres_adc, t_fine, c),
        gas_ohm,
    }
}

/// A probed BME680 or BME688 and its calibration.
#[derive(Clone, Copy, Debug)]
pub struct Bme680 {
    /// The I2C address it answered on.
    pub addr: u8,
    /// The chip variant.
    pub variant: Variant,
    calib: Calib,
}

/// Writes one register (a 2-byte write from the stack).
async fn write_reg<I: I2c>(i2c: &mut I, addr: u8, reg: u8, val: u8) -> Result<(), Error<I::Error>> {
    i2c.write(addr, &[reg, val]).await.map_err(Error::I2c)
}

/// Reads consecutive registers starting at `reg`.
async fn read_regs<I: I2c>(
    i2c: &mut I,
    addr: u8,
    reg: u8,
    buf: &mut [u8],
) -> Result<(), Error<I::Error>> {
    i2c.write_read(addr, &[reg], buf).await.map_err(Error::I2c)
}

impl Bme680 {
    /// Finds the sensor at 0x76, then 0x77: reads the chip ID, soft-resets
    /// the chip, waits 10 ms, reads the variant and the calibration.
    ///
    /// The chip ID is checked before the reset so that a different device
    /// at one of the addresses is never reset. Returns [`Error::WrongChip`]
    /// when a device answered but none had the BME680 chip ID, otherwise
    /// the bus error of the last address tried.
    pub async fn probe<I: I2c, D: DelayNs>(
        i2c: &mut I,
        d: &mut D,
    ) -> Result<Self, Error<I::Error>> {
        let mut last = Error::WrongChip;
        let mut wrong_chip = false;
        for addr in ADDRS {
            let mut id = [0u8; 1];
            match read_regs(i2c, addr, reg::CHIP_ID, &mut id).await {
                Ok(()) if id[0] == CHIP_ID => return Self::init(i2c, d, addr).await,
                Ok(()) => wrong_chip = true,
                Err(e) => last = e,
            }
        }
        Err(if wrong_chip { Error::WrongChip } else { last })
    }

    async fn init<I: I2c, D: DelayNs>(
        i2c: &mut I,
        d: &mut D,
        addr: u8,
    ) -> Result<Self, Error<I::Error>> {
        write_reg(i2c, addr, reg::SOFT_RESET, SOFT_RESET_CMD).await?;
        d.delay_us(RESET_US).await;
        let mut id = [0u8; 1];
        read_regs(i2c, addr, reg::CHIP_ID, &mut id).await?;
        if id[0] != CHIP_ID {
            return Err(Error::WrongChip);
        }
        let mut variant = [0u8; 1];
        read_regs(i2c, addr, reg::VARIANT_ID, &mut variant).await?;
        let mut c1 = [0u8; 23];
        let mut c2 = [0u8; 14];
        let mut c3 = [0u8; 5];
        read_regs(i2c, addr, reg::COEFF1, &mut c1).await?;
        read_regs(i2c, addr, reg::COEFF2, &mut c2).await?;
        read_regs(i2c, addr, reg::COEFF3, &mut c3).await?;
        Ok(Bme680 {
            addr,
            variant: Variant::from_id(variant[0]),
            calib: parse_calib(&c1, &c2, &c3),
        })
    }

    /// The calibration read at probe time.
    pub fn calib(&self) -> &Calib {
        &self.calib
    }

    /// Runs one forced-mode measurement: T ×2, P ×16, H ×1, IIR off, heater
    /// 320 °C for 150 ms (set point for 25 °C ambient).
    ///
    /// Waits the measurement and heater time, then reads field 0 up to
    /// [`POLL_TRIES`] times, [`POLL_US`] apart, until the new-data bit is
    /// set; returns [`Error::NotReady`] otherwise.
    pub async fn measure<I: I2c, D: DelayNs>(
        &self,
        i2c: &mut I,
        d: &mut D,
    ) -> Result<Bme680Reading, Error<I::Error>> {
        let a = self.addr;
        let ctrl_meas = (OS_T << 5) | (OS_P << 2);
        write_reg(i2c, a, reg::CTRL_HUM, OS_H).await?;
        write_reg(i2c, a, reg::CTRL_MEAS, ctrl_meas | MODE_SLEEP).await?;
        write_reg(i2c, a, reg::CONFIG, 0).await?;
        write_reg(i2c, a, reg::GAS_WAIT0, calc_gas_wait(HEATER_MS)).await?;
        let res_heat = calc_res_heat(HEATER_TEMP_C, AMBIENT_C, &self.calib);
        write_reg(i2c, a, reg::RES_HEAT0, res_heat).await?;
        // nb_conv = 0 selects heater set point 0.
        write_reg(
            i2c,
            a,
            reg::CTRL_GAS_1,
            self.variant.run_gas() << RUN_GAS_POS,
        )
        .await?;
        write_reg(i2c, a, reg::CTRL_MEAS, ctrl_meas | MODE_FORCED).await?;

        d.delay_us(meas_dur_us(OS_T, OS_P, OS_H) + u32::from(HEATER_MS) * 1000)
            .await;

        for _ in 0..POLL_TRIES {
            let mut buf = [0u8; 17];
            read_regs(i2c, a, reg::FIELD0, &mut buf).await?;
            let raw = parse_field(&buf, self.variant);
            if raw.new_data {
                return Ok(compensate(&raw, &self.calib, self.variant));
            }
            d.delay_us(POLL_US).await;
        }
        Err(Error::NotReady)
    }
}
