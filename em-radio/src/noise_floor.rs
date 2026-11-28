//! Noise-floor estimator: an EMA over idle-channel RSSI medians.
//!
//! Port of ZephCore `NoiseFloorEstimator.h`, the RSSI timing helpers of
//! `radio_common.h` and the constants of `radio_tuning.h`. Pure arithmetic;
//! the radio service owns the sampler (when to read, the idle-RX guards, the
//! median-of-N burst) and feeds each median in here.

/// EMA weight is `1 / 2^EMA_SHIFT`; also the number of warm-up ticks.
pub const EMA_SHIFT: u32 = 3;
/// RSSI reads per sample; the median is folded in.
pub const SAMPLES_PER_TICK: usize = 8;
/// Every this many ticks a sample is accepted unfiltered (power of two).
pub const UNGUARDED_INTERVAL: u8 = 16;
/// A sample this many dB above the floor is rejected as interference.
pub const SAMPLING_THRESHOLD_DB: i32 = 14;
/// Upper clamp of the floor, dBm.
pub const CEILING_DBM: i32 = -50;
/// dB above the floor at which the channel counts as visibly busy.
pub const QUIET_GUARD_DB: i32 = 7;

/// Outcome of [`NoiseFloorEstimator::update`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Update {
    /// First sample: the floor was seeded from it.
    Seeded,
    /// The sample was taken as interference and ignored.
    Rejected,
    /// The sample was folded into the floor.
    Updated,
}

/// EMA noise-floor estimate. See the module docs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct NoiseFloorEstimator {
    floor: Option<i32>,
    unguarded: u8,
}

impl NoiseFloorEstimator {
    /// An unseeded estimator.
    pub const fn new() -> Self {
        Self {
            floor: None,
            unguarded: 0,
        }
    }

    /// The floor in dBm; 0 until the first sample (ZephCore's sentinel).
    pub fn floor(&self) -> i32 {
        self.floor.unwrap_or(0)
    }

    /// Whether a sample has been taken.
    pub fn is_seeded(&self) -> bool {
        self.floor.is_some()
    }

    /// Ticks since seeding (wraps at 255; only the low bits matter).
    pub fn tick(&self) -> u8 {
        self.unguarded
    }

    /// Whether `rssi` is at the floor, judged before it is folded in. An
    /// unseeded estimator calls everything quiet.
    pub fn is_quiet(&self, rssi: i32) -> bool {
        self.floor.is_none_or(|f| rssi <= f + QUIET_GUARD_DB)
    }

    /// Fold one sample in, clamped to `[floor_min, CEILING_DBM]`.
    ///
    /// The first `2^EMA_SHIFT` ticks accept every sample; after that a sample
    /// [`SAMPLING_THRESHOLD_DB`] or more above the floor is rejected, except
    /// every [`UNGUARDED_INTERVAL`]th tick so that a sustained rise is still
    /// tracked. The step rounds to nearest, symmetric in sign.
    pub fn update(&mut self, rssi: i32, floor_min: i32) -> Update {
        let clamp = |v: i32| v.max(floor_min).min(CEILING_DBM);
        let Some(floor) = self.floor else {
            self.floor = Some(clamp(rssi));
            self.unguarded = 0;
            return Update::Seeded;
        };
        let w = 1i32 << EMA_SHIFT;
        let warmup = i32::from(self.unguarded) < w;
        let periodic = !warmup && self.unguarded & (UNGUARDED_INTERVAL - 1) == 0;
        self.unguarded = self.unguarded.wrapping_add(1);
        if !warmup && !periodic && rssi >= floor + SAMPLING_THRESHOLD_DB {
            return Update::Rejected;
        }
        let diff = rssi - floor;
        let half = if diff > 0 { w / 2 } else { -(w / 2) };
        self.floor = Some(clamp(floor + (diff + half) / w));
        Update::Updated
    }
}

/// Sort `samples` and return the median (mean of the two middle values,
/// truncated toward zero, for an even count); 0 for an empty slice.
pub fn sort_and_median(samples: &mut [i16]) -> i32 {
    samples.sort_unstable();
    let n = samples.len();
    if n == 0 {
        return 0;
    }
    if n % 2 == 1 {
        return i32::from(samples[n / 2]);
    }
    (i32::from(samples[n / 2 - 1]) + i32::from(samples[n / 2])) / 2
}

/// Whole kHz of a bandwidth, truncated as ZephCore's prefs carry it
/// (62 500 Hz is 62).
fn bw_khz(bw_hz: u32) -> u32 {
    bw_hz / 1000
}

/// RSSI averaging window in µs (SX126x DS Table 13-82: 936 / BW_kHz,
/// rounded up).
pub fn rssi_avg_window_us(bw_hz: u32) -> u32 {
    let bw = bw_khz(bw_hz).max(1);
    936u32.div_ceil(bw)
}

/// Time after RX entry before an RSSI read is settled: 16 windows.
pub fn rssi_settle_delay_us(bw_hz: u32) -> u32 {
    rssi_avg_window_us(bw_hz) * 16
}

/// Lowest physically possible floor for a bandwidth, dBm: thermal noise kTB
/// at 290 K, `-174 + 10·log10(BW)`. A reading below it is a bad read.
pub fn floor_min_dbm(bw_hz: u32) -> i32 {
    match bw_khz(bw_hz) {
        7 => -135,
        10 => -134,
        15 => -132,
        20 => -131,
        31 => -129,
        41 => -128,
        62 => -126,
        125 => -123,
        250 => -120,
        500 => -117,
        200 | 203 => -121,
        400 | 406 => -118,
        800 | 812 => -115,
        1000 => -114,
        _ => -123,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seeds_then_warms_up() {
        let mut e = NoiseFloorEstimator::new();
        assert_eq!(e.floor(), 0);
        assert!(!e.is_seeded());
        assert!(e.is_quiet(-20));
        assert_eq!(e.update(-110, -126), Update::Seeded);
        assert_eq!(e.floor(), -110);
        // Warm-up: a sample far above the floor is still taken.
        // diff = 40 -> (40 + 4) / 8 = 5.
        assert_eq!(e.update(-70, -126), Update::Updated);
        assert_eq!(e.floor(), -105);
    }

    #[test]
    fn seed_is_clamped() {
        let mut e = NoiseFloorEstimator::new();
        e.update(-140, -126);
        assert_eq!(e.floor(), -126);
        let mut e = NoiseFloorEstimator::new();
        e.update(-20, -126);
        assert_eq!(e.floor(), CEILING_DBM);
    }

    #[test]
    fn rounding_is_symmetric() {
        let mut e = NoiseFloorEstimator::new();
        e.update(-100, -126);
        // diff -3: (-3 - 4) / 8 = 0 (truncation toward zero, as in C).
        e.update(-103, -126);
        assert_eq!(e.floor(), -100);
        // diff -4: (-4 - 4) / 8 = -1.
        e.update(-104, -126);
        assert_eq!(e.floor(), -101);
        // diff +4: (4 + 4) / 8 = 1.
        e.update(-97, -126);
        assert_eq!(e.floor(), -100);
        // diff 0 leaves it.
        e.update(-100, -126);
        assert_eq!(e.floor(), -100);
    }

    #[test]
    fn rejects_interference_after_warmup_except_periodic() {
        let mut e = NoiseFloorEstimator::new();
        e.update(-110, -126);
        for _ in 0..8 {
            assert_eq!(e.update(-110, -126), Update::Updated);
        }
        // Tick 8: past warm-up, 8 & 15 != 0 -> guarded.
        assert_eq!(e.update(-96, -126), Update::Rejected);
        assert_eq!(e.update(-97, -126), Update::Updated); // 13 dB: under threshold
        let f = e.floor();
        // Ticks 10..=15 guarded, tick 16 unguarded.
        for _ in 10..16 {
            assert_eq!(e.update(f + 30, -126), Update::Rejected);
        }
        assert_eq!(e.update(f + 30, -126), Update::Updated);
    }

    #[test]
    fn quiet_guard() {
        let mut e = NoiseFloorEstimator::new();
        e.update(-110, -126);
        assert!(e.is_quiet(-103));
        assert!(!e.is_quiet(-102));
    }

    #[test]
    fn median_even_and_odd() {
        let mut s = [-100, -90, -120, -101, -99, -98, -97, -110];
        // Sorted: -120 -110 -101 -100 -99 -98 -97 -90 -> (-100 + -99) / 2.
        assert_eq!(sort_and_median(&mut s), -99);
        assert_eq!(s[0], -120);
        let mut s = [-5, -1, -3];
        assert_eq!(sort_and_median(&mut s), -3);
        let mut s = [-100, -101];
        assert_eq!(sort_and_median(&mut s), -100);
    }

    // UNIT-NOISE-001..004: moved from embermesh `ext/noise_floor.rs` (W6),
    // IDs and expected values unchanged.

    /// UNIT-NOISE-001.
    #[test]
    fn unit_noise_001_seed_within_clamp() {
        let mut e = NoiseFloorEstimator::new();
        assert!(!e.is_seeded() && e.floor() == 0 && e.is_quiet(-20));
        assert_eq!(e.update(-130, -123), Update::Seeded);
        assert_eq!(e.floor(), -123);
        let mut hot = NoiseFloorEstimator::new();
        assert_eq!(hot.update(-40, -123), Update::Seeded);
        assert_eq!(hot.floor(), CEILING_DBM);
        let mut mid = NoiseFloorEstimator::new();
        mid.update(-104, -123);
        assert!(mid.floor() == -104 && mid.tick() == 0);
    }

    /// UNIT-NOISE-002.
    #[test]
    fn unit_noise_002_warmup_gate_periodic_bypass() {
        let mut e = NoiseFloorEstimator::new();
        e.update(-110, -130);
        let w = 1 << EMA_SHIFT;
        let p = i32::from(UNGUARDED_INTERVAL);
        for _ in 0..w {
            assert_eq!(e.update(-60, -130), Update::Updated);
        }
        let warmed = e.floor();
        assert!(warmed > -110);
        for _ in w..p {
            assert_eq!(
                e.update(warmed + SAMPLING_THRESHOLD_DB, -130),
                Update::Rejected
            );
        }
        assert_eq!(e.floor(), warmed);
        assert_eq!(
            e.update(warmed + SAMPLING_THRESHOLD_DB, -130),
            Update::Updated
        );
        assert!(e.floor() > warmed);
        let f = e.floor();
        assert_eq!(
            e.update(f + SAMPLING_THRESHOLD_DB - 1, -130),
            Update::Updated
        );
    }

    /// UNIT-NOISE-003.
    #[test]
    fn unit_noise_003_rounding_symmetric_dead_zone() {
        let mut down = NoiseFloorEstimator::new();
        down.update(-100, -130);
        for _ in 0..200 {
            down.update(-110, -130);
        }
        assert_eq!(down.floor(), -107);
        let mut up = NoiseFloorEstimator::new();
        up.update(-110, -130);
        for _ in 0..7 {
            up.update(-100, -130);
        }
        let mut one = NoiseFloorEstimator::new();
        one.update(-100, -130);
        one.update(-96, -130);
        assert_eq!(one.floor(), -99);
        one.update(-103, -130);
        assert_eq!(one.floor(), -100);
        one.update(-97, -130);
        assert_eq!(one.floor(), -100);
        assert!(up.floor() > -110 && up.floor() <= -103);
    }

    /// UNIT-NOISE-004.
    #[test]
    fn unit_noise_004_median_and_quiet() {
        let mut s = [-90i16, -110, -100, -120, -95, -105, -115, -101];
        assert_eq!(sort_and_median(&mut s), -103);
        assert!(s.windows(2).all(|w| w[0] <= w[1]));
        let mut e = NoiseFloorEstimator::new();
        e.update(-110, -130);
        assert!(e.is_quiet(-110 + QUIET_GUARD_DB));
        assert!(!e.is_quiet(-110 + QUIET_GUARD_DB + 1));
    }

    #[test]
    fn median_odd_and_empty() {
        assert_eq!(sort_and_median(&mut []), 0);
        assert_eq!(sort_and_median(&mut [-90, -100, -95]), -95);
    }

    #[test]
    fn floor_min_above_ceiling_does_not_panic() {
        let mut e = NoiseFloorEstimator::new();
        e.update(-80, -40);
        assert_eq!(e.floor(), CEILING_DBM);
    }

    #[test]
    fn rssi_timing() {
        assert_eq!(rssi_avg_window_us(62_500), 16); // ceil(936 / 62)
        assert_eq!(rssi_avg_window_us(125_000), 8);
        assert_eq!(rssi_avg_window_us(500_000), 2);
        assert_eq!(rssi_avg_window_us(7_812), 134);
        assert_eq!(rssi_avg_window_us(0), 936);
        assert_eq!(rssi_settle_delay_us(62_500), 256);
    }

    #[test]
    fn thermal_floor_table() {
        assert_eq!(floor_min_dbm(62_500), -126);
        assert_eq!(floor_min_dbm(7_812), -135);
        assert_eq!(floor_min_dbm(203_000), -121);
        assert_eq!(floor_min_dbm(1_000_000), -114);
        assert_eq!(floor_min_dbm(3_000), -123);
    }
}
