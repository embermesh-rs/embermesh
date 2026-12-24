//! Noise-floor estimator: an EMA over idle-channel RSSI medians.
//!
//! Port of ZephCore `NoiseFloorEstimator.h`, the RSSI timing helpers of
//! `radio_common.h` and the constants of `radio_tuning.h`. Pure arithmetic;
//! the radio service owns the sampler (when to read, the idle-RX guards, the
//! median-of-N burst, the second reading of a suspicious one) and feeds each
//! median in here.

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
/// A sample this many dB below the floor is read again before it counts.
pub const CONFIRM_DB: i32 = 6;
/// Time until that second reading, ms. The SX126x's GetRssiInst answers about -127 dBm when the
/// receiver starts and takes about 8 ms to climb to the channel's level.
pub const CONFIRM_DELAY_MS: u64 = 10;

/// Outcome of [`NoiseFloorEstimator::update`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Update {
    /// First sample: the floor was seeded from it.
    Seeded,
    /// The sample was taken as interference, or was too low to be a reading of the channel, and
    /// ignored.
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

    /// Ticks since seeding, up to 255, then from 240 again: only the low bits matter once the
    /// warm-up is over, and it must not come round again.
    pub fn tick(&self) -> u8 {
        self.unguarded
    }

    /// Whether `rssi` is at the floor, judged before it is folded in. An
    /// unseeded estimator calls everything quiet.
    pub fn is_quiet(&self, rssi: i32) -> bool {
        self.floor.is_none_or(|f| rssi <= f + QUIET_GUARD_DB)
    }

    /// Whether to read again, [`CONFIRM_DELAY_MS`] later, before `rssi` counts: a first sample,
    /// or one [`CONFIRM_DB`] or more below the floor. A receiver that has just started is a
    /// likelier cause than a quieter channel.
    pub fn wants_confirm(&self, rssi: i32) -> bool {
        self.floor.is_none_or(|f| rssi <= f - CONFIRM_DB)
    }

    /// Fold one sample in, clamped to [`CEILING_DBM`].
    ///
    /// A sample below `floor_min` ([`floor_min_dbm`]) is rejected: no channel reads that low.
    ///
    /// The first `2^EMA_SHIFT` ticks accept every other sample and weigh them
    /// equally (a running mean), so that a bad seed neither locks the real
    /// floor out nor lingers. After that a sample
    /// [`SAMPLING_THRESHOLD_DB`] or more above the floor is rejected, except
    /// every [`UNGUARDED_INTERVAL`]th tick so that a sustained rise is still
    /// tracked. The step rounds to nearest, symmetric in sign.
    pub fn update(&mut self, rssi: i32, floor_min: i32) -> Update {
        if rssi < floor_min {
            return Update::Rejected;
        }
        let clamp = |v: i32| v.max(floor_min).min(CEILING_DBM);
        let Some(floor) = self.floor else {
            self.floor = Some(clamp(rssi));
            self.unguarded = 0;
            return Update::Seeded;
        };
        let w = 1i32 << EMA_SHIFT;
        let warmup = i32::from(self.unguarded) < w;
        let periodic = !warmup && self.unguarded & (UNGUARDED_INTERVAL - 1) == 0;
        // 1/2, 1/3 .. 1/w during warm-up.
        let div = w.min(i32::from(self.unguarded) + 2);
        // ZephCore's counter wraps to 0, which repeats the warm-up every 256 ticks: one sample of
        // interference then counts for half the floor.
        self.unguarded = self
            .unguarded
            .checked_add(1)
            .unwrap_or(u8::MAX - (UNGUARDED_INTERVAL - 1));
        if !warmup && !periodic && rssi >= floor + SAMPLING_THRESHOLD_DB {
            return Update::Rejected;
        }
        let diff = rssi - floor;
        let half = if diff > 0 { div / 2 } else { -(div / 2) };
        self.floor = Some(clamp(floor + (diff + half) / div));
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

    /// An estimator at `floor`, past warm-up.
    fn warmed(floor: i32, floor_min: i32) -> NoiseFloorEstimator {
        let mut e = NoiseFloorEstimator::new();
        for _ in 0..=1 << EMA_SHIFT {
            e.update(floor, floor_min);
        }
        assert_eq!(e.floor(), floor);
        e
    }

    #[test]
    fn seeds_then_warms_up() {
        let mut e = NoiseFloorEstimator::new();
        assert_eq!(e.floor(), 0);
        assert!(!e.is_seeded());
        assert!(e.is_quiet(-20));
        assert_eq!(e.update(-110, -126), Update::Seeded);
        assert_eq!(e.floor(), -110);
        // Warm-up: a sample far above the floor is still taken, and weighs as much as the seed.
        // diff = 40 -> (40 + 1) / 2 = 20.
        assert_eq!(e.update(-70, -126), Update::Updated);
        assert_eq!(e.floor(), -90);
    }

    #[test]
    fn seed_is_checked_and_clamped() {
        let mut e = NoiseFloorEstimator::new();
        assert_eq!(e.update(-140, -126), Update::Rejected);
        assert!(!e.is_seeded());
        assert_eq!(e.update(-126, -126), Update::Seeded);
        assert_eq!(e.floor(), -126);
        let mut e = NoiseFloorEstimator::new();
        e.update(-20, -126);
        assert_eq!(e.floor(), CEILING_DBM);
    }

    #[test]
    fn rounding_is_symmetric() {
        // Past warm-up the step is 1/8.
        let mut e = warmed(-100, -126);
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

    /// The tick counter runs on for ever, the warm-up comes once.
    #[test]
    fn the_warm_up_does_not_come_round_again() {
        let mut e = warmed(-110, -126);
        for i in 0..2_000 {
            let periodic = e.tick().is_multiple_of(UNGUARDED_INTERVAL);
            let was = e.floor();
            let got = e.update(-70, -126);
            if periodic {
                // At most an eighth of the 40 dB.
                assert_eq!(got, Update::Updated, "sample {i}");
                assert!(e.floor() - was <= 5, "sample {i}: {was} to {}", e.floor());
            } else {
                assert_eq!(got, Update::Rejected, "sample {i}");
            }
            // Back to the quiet level, to keep the 40 dB.
            e.floor = Some(-110);
        }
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

    // UNIT-NOISE-001..005: IDs and expected values of ZephCore 1.19.1
    // (`tests/unit/radio_tests.cpp`).

    /// UNIT-NOISE-001.
    #[test]
    fn unit_noise_001_seed_within_clamp() {
        let mut e = NoiseFloorEstimator::new();
        assert!(!e.is_seeded() && e.floor() == 0 && e.is_quiet(-20));
        // Below the thermal floor: not a reading, so it cannot seed.
        assert_eq!(e.update(-130, -123), Update::Rejected);
        assert!(!e.is_seeded());
        assert_eq!(e.update(-123, -123), Update::Seeded);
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
        let mut down = warmed(-100, -130);
        for _ in 0..200 {
            down.update(-110, -130);
        }
        assert_eq!(down.floor(), -107);
        let mut one = warmed(-100, -130);
        one.update(-96, -130);
        assert_eq!(one.floor(), -99);
        one.update(-103, -130);
        assert_eq!(one.floor(), -100);
        one.update(-97, -130);
        assert_eq!(one.floor(), -100);
        // The same upwards.
        let mut up = warmed(-110, -130);
        for _ in 0..200 {
            up.update(-100, -130);
        }
        assert_eq!(up.floor(), -103);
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

    /// UNIT-NOISE-005.
    #[test]
    fn unit_noise_005_warmup_mean_and_confirm() {
        // A low seed (the dip after the receiver starts) is mostly gone after warm-up.
        let mut e = NoiseFloorEstimator::new();
        assert!(e.wants_confirm(-104)); // unseeded: every seed is read twice
        e.update(-112, -126);
        for _ in 0..1 << EMA_SHIFT {
            e.update(-104, -126);
        }
        assert!((-106..=-104).contains(&e.floor()), "{}", e.floor());
        // Seeded: only readings well below the floor are read again.
        let f = e.floor();
        assert!(!e.wants_confirm(f - CONFIRM_DB + 1));
        assert!(e.wants_confirm(f - CONFIRM_DB));
        // The chip's empty reading below the thermal floor never moves the floor.
        assert_eq!(e.update(-127, -126), Update::Rejected);
        assert_eq!(e.floor(), f);
        // A genuine drop above the thermal floor is still tracked.
        assert_eq!(e.update(f - 10, -126), Update::Updated);
        assert!(e.floor() < f);
    }

    #[test]
    fn median_odd_and_empty() {
        assert_eq!(sort_and_median(&mut []), 0);
        assert_eq!(sort_and_median(&mut [-90, -100, -95]), -95);
    }

    #[test]
    fn floor_min_above_ceiling_does_not_panic() {
        let mut e = NoiseFloorEstimator::new();
        e.update(-30, -40);
        assert_eq!(e.floor(), CEILING_DBM);
        e.update(-30, -40);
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
