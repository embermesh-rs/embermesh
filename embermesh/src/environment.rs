//! Environment-sensor telemetry: what `ZephyrSensorManager::querySensors` adds under
//! `TELEM_PERM_ENVIRONMENT`, for the SHTC3 and the BME680.
//!
//! The platform samples the sensors on its own schedule and keeps the last reading of each in an
//! [`EnvSnapshot`]; [`append_environment`] turns that into CayenneLPP records, synchronously and
//! without touching a bus. Each detected sensor takes the next channel after the node's own
//! ([`TELEM_CHANNEL_SELF`]), in probe order, whether or not its reading is usable, so a failed
//! read never shifts the channels of the sensors after it.
//!
//! One difference from ZephCore: the BME680 also reports its gas resistance (a generic-sensor
//! record after the altitude), as plain MeshCore does.

use crate::board::TelemetryLpp;
use crate::roles::sensor::TELEM_CHANNEL_SELF;

/// `TELEM_PERM_ENVIRONMENT`: the requester may see the environment sensors.
pub const TELEM_PERM_ENVIRONMENT: u8 = 0x04;

/// Number of environment sensor slots. Probe order: 0 = SHTC3, 1 = BME680.
pub const ENV_SLOTS: usize = 2;

/// A reading older than this (in ms) is not reported.
pub const ENV_MAX_AGE_MS: u64 = 180_000;

/// One sampling of an environment sensor; a field the sensor does not have, or failed to read,
/// is `None`.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct EnvReading {
    /// Air temperature in degrees Celsius.
    pub temperature_c: Option<f32>,
    /// Relative humidity in percent.
    pub humidity_pct: Option<f32>,
    /// Barometric pressure in hPa.
    pub pressure_hpa: Option<f32>,
    /// Gas resistance in ohm (BME680).
    pub gas_ohm: Option<u32>,
}

/// One sensor slot: whether the sensor was detected, and its last reading with the time it was
/// taken (ms since boot).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct EnvSlot {
    /// The sensor answered at probe time; a present slot owns a channel.
    pub present: bool,
    /// The last good reading and when it was taken.
    pub last: Option<(EnvReading, u64)>,
}

impl EnvSlot {
    /// No sensor.
    pub const EMPTY: Self = Self {
        present: false,
        last: None,
    };
}

/// The slots in probe order.
pub type EnvSnapshot = [EnvSlot; ENV_SLOTS];

/// With `TELEM_PERM_ENVIRONMENT` in `perm_mask`: each present slot takes channel
/// `TELEM_CHANNEL_SELF + 1..` in order. A reading no older than [`ENV_MAX_AGE_MS`] adds
/// temperature, humidity, pressure, altitude (when there is a pressure), then gas resistance;
/// a stale or missing one adds nothing but keeps its channel. Returns whether anything was
/// added. A full buffer drops what does not fit.
pub fn append_environment(
    s: &EnvSnapshot,
    perm_mask: u8,
    now_ms: u64,
    out: &mut TelemetryLpp,
) -> bool {
    if perm_mask & TELEM_PERM_ENVIRONMENT == 0 {
        return false;
    }
    let mut added = false;
    let mut ch = TELEM_CHANNEL_SELF;
    for slot in s.iter().filter(|s| s.present) {
        ch = ch.wrapping_add(1);
        let Some((r, at)) = slot.last else { continue };
        if now_ms.saturating_sub(at) > ENV_MAX_AGE_MS {
            continue;
        }
        if let Some(t) = r.temperature_c {
            added |= out.add_temperature(ch, t).is_ok();
        }
        if let Some(h) = r.humidity_pct {
            added |= out.add_relative_humidity(ch, h).is_ok();
        }
        if let Some(p) = r.pressure_hpa {
            added |= out.add_barometric_pressure(ch, p).is_ok();
            added |= out.add_altitude(ch, pressure_altitude_m(p)).is_ok();
        }
        if let Some(g) = r.gas_ohm {
            added |= out.add_generic_sensor(ch, g as f32).is_ok();
        }
    }
    added
}

/// Altitude in metres from a pressure in hPa, standard atmosphere with 1013.25 hPa at sea level:
/// `44330 * (1 - (hpa / 1013.25)^0.1903)`, as ZephCore and upstream compute it. There is no
/// libm in the core, so the power is `exp(0.1903 * ln(x))` from series; accurate to well under
/// 0.1 m over 300..1100 hPa. A pressure of zero or less gives 44330 (the limit of the formula);
/// NaN stays NaN.
pub fn pressure_altitude_m(hpa: f32) -> f32 {
    if hpa.is_nan() {
        return f32::NAN;
    }
    if hpa <= 0.0 {
        return 44330.0;
    }
    let ratio = hpa / 1013.25;
    44330.0 * (1.0 - exp_f32(0.1903 * ln_f32(ratio)))
}

/// Natural log for finite positive `x`: split off the binary exponent, then an `atanh` series on
/// the mantissa mapped to `[0.75, 1.5)`.
fn ln_f32(x: f32) -> f32 {
    const LN2: f32 = core::f32::consts::LN_2;
    let bits = x.to_bits();
    let mut e = ((bits >> 23) & 0xff) as i32 - 127;
    if e == -127 {
        // Subnormal: scale up by 2^24 first.
        return ln_f32(x * 16_777_216.0) - 24.0 * LN2;
    }
    let mut m = f32::from_bits((bits & 0x007f_ffff) | 0x3f80_0000); // [1, 2)
    if m >= 1.5 {
        m *= 0.5;
        e += 1;
    }
    let s = (m - 1.0) / (m + 1.0);
    let s2 = s * s;
    // |s| <= 0.2, so s^11 is below the f32 rounding error.
    let series = 1.0 + s2 * (1.0 / 3.0 + s2 * (1.0 / 5.0 + s2 * (1.0 / 7.0 + s2 * (1.0 / 9.0))));
    2.0 * s * series + e as f32 * LN2
}

/// `exp(y)` for the small `|y|` the altitude needs: `exp(y / 8)` by Taylor, cubed three times.
fn exp_f32(y: f32) -> f32 {
    let z = y / 8.0;
    let mut term = 1.0f32;
    let mut sum = 1.0f32;
    for k in 1..=7 {
        term *= z / k as f32;
        sum += term;
    }
    let s2 = sum * sum;
    let s4 = s2 * s2;
    s4 * s4
}

#[cfg(test)]
mod tests {
    use super::*;
    use meshcore::lpp::{
        LPP_ALTITUDE, LPP_BAROMETRIC_PRESSURE, LPP_GENERIC_SENSOR, LPP_RELATIVE_HUMIDITY,
        LPP_TEMPERATURE,
    };

    fn full() -> EnvReading {
        EnvReading {
            temperature_c: Some(21.5),
            humidity_pct: Some(40.0),
            pressure_hpa: Some(1000.0),
            gas_ohm: Some(12_345),
        }
    }

    fn slot(r: EnvReading, at: u64) -> EnvSlot {
        EnvSlot {
            present: true,
            last: Some((r, at)),
        }
    }

    /// (channel, type) of each record.
    fn records(out: &TelemetryLpp) -> std::vec::Vec<(u8, u8)> {
        let b = out.as_bytes();
        let mut v = std::vec::Vec::new();
        let mut i = 0;
        while i + 1 < b.len() {
            v.push((b[i], b[i + 1]));
            i += 2 + meshcore::lpp::LppData::data_size(b[i + 1]);
        }
        assert_eq!(i, b.len());
        v
    }

    #[test]
    fn both_present_take_channels_two_and_three() {
        assert_eq!(TELEM_CHANNEL_SELF, 1);
        let s = [
            slot(
                EnvReading {
                    temperature_c: Some(20.0),
                    humidity_pct: Some(50.0),
                    ..Default::default()
                },
                0,
            ),
            slot(full(), 0),
        ];
        let mut out = TelemetryLpp::new();
        assert!(append_environment(&s, TELEM_PERM_ENVIRONMENT, 0, &mut out));
        let r = records(&out);
        assert_eq!(
            r,
            [
                (2, LPP_TEMPERATURE),
                (2, LPP_RELATIVE_HUMIDITY),
                (3, LPP_TEMPERATURE),
                (3, LPP_RELATIVE_HUMIDITY),
                (3, LPP_BAROMETRIC_PRESSURE),
                (3, LPP_ALTITUDE),
                (3, LPP_GENERIC_SENSOR),
            ]
        );
    }

    #[test]
    fn absent_shtc3_leaves_bme680_on_channel_two() {
        let s = [EnvSlot::EMPTY, slot(full(), 0)];
        let mut out = TelemetryLpp::new();
        assert!(append_environment(&s, TELEM_PERM_ENVIRONMENT, 0, &mut out));
        assert!(records(&out).iter().all(|&(c, _)| c == 2));
        assert_eq!(records(&out).len(), 5);
    }

    #[test]
    fn present_but_failed_shtc3_keeps_its_channel() {
        let s = [
            EnvSlot {
                present: true,
                last: None,
            },
            slot(full(), 0),
        ];
        let mut out = TelemetryLpp::new();
        assert!(append_environment(&s, TELEM_PERM_ENVIRONMENT, 0, &mut out));
        assert!(records(&out).iter().all(|&(c, _)| c == 3));
    }

    #[test]
    fn no_permission_or_no_sensor_adds_nothing() {
        let s = [slot(full(), 0), slot(full(), 0)];
        let mut out = TelemetryLpp::new();
        assert!(!append_environment(&s, 0x01 | 0x02, 0, &mut out));
        assert!(out.is_empty());
        assert!(!append_environment(
            &[EnvSlot::EMPTY; ENV_SLOTS],
            TELEM_PERM_ENVIRONMENT,
            0,
            &mut out
        ));
        assert!(out.is_empty());
    }

    #[test]
    fn staleness_boundary() {
        let s = [slot(full(), 1_000), EnvSlot::EMPTY];
        let mut out = TelemetryLpp::new();
        let at = 1_000 + ENV_MAX_AGE_MS;
        assert!(append_environment(&s, TELEM_PERM_ENVIRONMENT, at, &mut out));
        out.reset();
        assert!(!append_environment(
            &s,
            TELEM_PERM_ENVIRONMENT,
            at + 1,
            &mut out
        ));
        assert!(out.is_empty());
        // A reading stamped after `now` is not stale.
        assert!(append_environment(&s, TELEM_PERM_ENVIRONMENT, 0, &mut out));
    }

    #[test]
    fn stale_slot_keeps_its_channel() {
        let s = [slot(full(), 0), slot(full(), 500_000)];
        let mut out = TelemetryLpp::new();
        assert!(append_environment(
            &s,
            TELEM_PERM_ENVIRONMENT,
            500_000,
            &mut out
        ));
        assert!(records(&out).iter().all(|&(c, _)| c == 3));
    }

    #[test]
    fn values_encode_as_lpp() {
        let s = [EnvSlot::EMPTY, slot(full(), 0)];
        let mut out = TelemetryLpp::new();
        append_environment(&s, TELEM_PERM_ENVIRONMENT, 0, &mut out);
        let b = out.as_bytes();
        // temperature 21.5 -> 215 (0.1 degC)
        assert_eq!(&b[..4], &[2, LPP_TEMPERATURE, 0, 215]);
        // gas: generic sensor, 4 bytes big-endian, last record
        let n = b.len();
        assert_eq!(&b[n - 6..], &[2, LPP_GENERIC_SENSOR, 0, 0, 0x30, 0x39]);
    }

    #[test]
    fn partial_reading_and_full_buffer() {
        let s = [
            slot(
                EnvReading {
                    gas_ohm: Some(1),
                    ..Default::default()
                },
                0,
            ),
            EnvSlot::EMPTY,
        ];
        let mut out = TelemetryLpp::new();
        assert!(append_environment(&s, TELEM_PERM_ENVIRONMENT, 0, &mut out));
        assert_eq!(records(&out), [(2, LPP_GENERIC_SENSOR)]);
        // A full buffer drops what does not fit and reports nothing added.
        let mut small = crate::board::TelemetryLpp::with_max(3);
        assert!(!append_environment(
            &s,
            TELEM_PERM_ENVIRONMENT,
            0,
            &mut small
        ));
        assert!(small.is_empty());
    }

    #[test]
    fn altitude_matches_powf() {
        let mut p = 300.0f32;
        while p <= 1100.0 {
            let want = 44330.0 * (1.0 - (p / 1013.25).powf(0.1903));
            let got = pressure_altitude_m(p);
            assert!((got - want).abs() < 0.1, "{p}: {got} vs {want}");
            p += 0.25;
        }
        assert!(pressure_altitude_m(1013.25).abs() < 0.1);
        assert_eq!(pressure_altitude_m(0.0), 44330.0);
        assert!(pressure_altitude_m(f32::NAN).is_nan());
    }
}
