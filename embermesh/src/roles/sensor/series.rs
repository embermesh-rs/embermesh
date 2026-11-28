//! The sensor's time series (upstream `TimeSeriesData.cpp`): a ring of readings taken at most
//! once per interval, and the min/max/average over a window of "seconds ago".

use meshcore::lpp::LppData;

/// A ring of `N` readings, one per `interval` seconds of the RTC.
///
/// A slot that was never written holds 0.0 and counts as a reading when it lies in the window,
/// as upstream. A window that starts after the first recording only reaches written slots on a
/// real clock, because an unwritten slot is placed `N * interval` seconds before the first one.
#[derive(Clone, Debug)]
pub struct TimeSeries<const N: usize> {
    data: [f32; N],
    next: u16,
    last_ts: u32,
    interval: u32,
}

/// The minimum, maximum and average of a window, with where they go in an LPP record
/// (`MinMaxAvg`). All three are NaN when the window held no reading.
#[derive(Clone, Copy, Debug)]
pub struct MinMaxAvg {
    /// Smallest reading.
    pub min: f32,
    /// Largest reading.
    pub max: f32,
    /// Mean of the readings.
    pub avg: f32,
    /// The LPP type the values are encoded as.
    pub lpp_type: u8,
    /// The LPP channel.
    pub channel: u8,
}

impl<const N: usize> TimeSeries<N> {
    const FITS: () = assert!(N > 0 && N <= u16::MAX as usize);

    /// An empty series taking a reading every `interval_secs`.
    pub const fn new(interval_secs: u32) -> Self {
        let () = Self::FITS;
        Self {
            data: [0.0; N],
            next: 0,
            last_ts: 0,
            interval: interval_secs,
        }
    }

    /// A series of which every byte is zero (interval 0), for a blank role in `.bss`; set the
    /// interval with [`set_interval`](Self::set_interval).
    pub const fn blank() -> Self {
        Self::new(0)
    }

    /// Sets the seconds between readings.
    pub fn set_interval(&mut self, interval_secs: u32) {
        self.interval = interval_secs;
    }

    /// Moves the recording time by a clock step of `delta` seconds, so the readings keep their
    /// age. 0 (nothing recorded yet) stays.
    pub fn shift(&mut self, delta: i64) {
        if self.last_ts != 0 {
            let t = (i64::from(self.last_ts) + delta).clamp(1, i64::from(u32::MAX));
            self.last_ts = t as u32;
        }
    }

    /// `recordData`: stores `v` if a full interval has passed since the last reading.
    pub fn record(&mut self, rtc_now: u32, v: f32) {
        if rtc_now >= self.last_ts.wrapping_add(self.interval) {
            self.last_ts = rtc_now;
            self.data[usize::from(self.next)] = v;
            self.next = ((usize::from(self.next) + 1) % N) as u16;
        }
    }

    /// `calcMinMaxAvg`: over the readings that are at least `end_ago` and less than `start_ago`
    /// seconds old.
    pub fn min_max_avg(
        &self,
        rtc_now: u32,
        start_ago: u32,
        end_ago: u32,
        channel: u8,
        lpp_type: u8,
    ) -> MinMaxAvg {
        let mut out = MinMaxAvg {
            min: f32::NAN,
            max: f32::NAN,
            avg: f32::NAN,
            lpp_type,
            channel,
        };
        let mut i = usize::from(self.next);
        let mut ago = rtc_now.wrapping_sub(self.last_ts);
        let mut count = 0u32;
        let mut total = 0.0f32;
        // From the most recent reading back to the oldest.
        for _ in 0..N {
            i = (i + N - 1) % N;
            if ago >= end_ago && ago < start_ago {
                let v = self.data[i];
                count += 1;
                total += v;
                if count == 1 {
                    out.min = v;
                    out.max = v;
                } else {
                    if v < out.min {
                        out.min = v;
                    }
                    if v > out.max {
                        out.max = v;
                    }
                }
            }
            ago = ago.wrapping_add(self.interval);
        }
        if count > 0 {
            out.avg = total / count as f32;
        }
        out
    }
}

/// Writes `value` as the LPP field of `lpp_type` (size, scale and sign from [`LppData`]),
/// rounded to the nearest step as ZephCore's encoder does (upstream truncates). Returns the bytes
/// written, or 0 if `dest` is too short. NaN is written as 0.
pub fn put_rounded(dest: &mut [u8], value: f32, lpp_type: u8) -> usize {
    let size = LppData::data_size(lpp_type);
    let mult = LppData::multiplier(lpp_type);
    let Some(dst) = dest.get_mut(..size) else {
        return 0;
    };
    let negative = value < 0.0;
    let magnitude = if negative { -value } else { value };
    // Float to int casts saturate and map NaN to 0.
    let mut v = (magnitude * mult as f32 + 0.5) as u32;
    if LppData::is_signed(lpp_type) && negative {
        let mask = if size >= 4 {
            u32::MAX
        } else {
            (1u32 << (size * 8)) - 1
        };
        v = mask.wrapping_sub(v & mask).wrapping_add(1);
    }
    for (i, b) in dst.iter_mut().enumerate() {
        let shift = (size - 1 - i) * 8;
        *b = if shift < 32 { (v >> shift) as u8 } else { 0 };
    }
    size
}

#[cfg(test)]
mod tests {
    use super::*;
    use meshcore::lpp::{LPP_TEMPERATURE, LPP_VOLTAGE};

    const T0: u32 = 1_700_000_000;

    #[test]
    fn records_once_per_interval() {
        let mut s = TimeSeries::<4>::new(300);
        s.record(T0, 3.9);
        s.record(T0 + 299, 1.0); // too soon
        s.record(T0 + 300, 3.8);
        let m = s.min_max_avg(T0 + 300, 301, 0, 1, LPP_VOLTAGE);
        assert_eq!((m.min, m.max), (3.8, 3.9));
        assert!((m.avg - 3.85).abs() < 1e-5);
        assert_eq!((m.channel, m.lpp_type), (1, LPP_VOLTAGE));
    }

    #[test]
    fn window_is_start_exclusive_end_inclusive() {
        let mut s = TimeSeries::<8>::new(300);
        for (k, v) in [4.0f32, 3.9, 3.8, 3.7].into_iter().enumerate() {
            s.record(T0 + 300 * k as u32, v);
        }
        let now = T0 + 900;
        // Ages: 3.7 is 0 s old, 3.8 is 300, 3.9 is 600, 4.0 is 900.
        let m = s.min_max_avg(now, 600, 300, 1, LPP_VOLTAGE);
        assert_eq!((m.min, m.max), (3.8, 3.8), "[300, 600) holds one reading");
        let m = s.min_max_avg(now, 601, 300, 1, LPP_VOLTAGE);
        assert_eq!((m.min, m.max), (3.8, 3.9));
        let m = s.min_max_avg(now, 901, 0, 1, LPP_VOLTAGE);
        assert_eq!((m.min, m.max), (3.7, 4.0));
    }

    #[test]
    fn empty_window_is_nan() {
        let mut s = TimeSeries::<4>::new(300);
        s.record(T0, 3.9);
        let m = s.min_max_avg(T0, 100, 50, 1, LPP_VOLTAGE);
        assert!(m.min.is_nan() && m.max.is_nan() && m.avg.is_nan());
        // An inverted window is empty too.
        let m = s.min_max_avg(T0, 0, 100, 1, LPP_VOLTAGE);
        assert!(m.avg.is_nan());
        // Nothing recorded: every slot is far in the past.
        let s = TimeSeries::<4>::new(300);
        let m = s.min_max_avg(T0, 3600, 0, 1, LPP_VOLTAGE);
        assert!(m.avg.is_nan());
    }

    #[test]
    fn ring_overwrites_the_oldest() {
        let mut s = TimeSeries::<3>::new(10);
        for k in 0..5u32 {
            s.record(T0 + 10 * k, k as f32);
        }
        // 0 and 1 are gone; 2, 3, 4 remain.
        let m = s.min_max_avg(T0 + 40, u32::MAX, 0, 1, LPP_VOLTAGE);
        assert_eq!((m.min, m.max, m.avg), (2.0, 4.0, 3.0));
    }

    #[test]
    fn a_26_hour_run_fills_the_ring() {
        let mut s = TimeSeries::<288>::new(300);
        for k in 0..1600u32 {
            // The sensor loop offers a reading every 60 s; one in five is kept.
            s.record(T0 + 60 * k, 3.0 + (k / 5) as f32 / 1000.0);
        }
        let now = T0 + 60 * 1599;
        let all = s.min_max_avg(now, 288 * 300 + 1, 0, 1, LPP_VOLTAGE);
        assert!((all.min - 3.032).abs() < 1e-4, "{}", all.min);
        assert!((all.max - 3.319).abs() < 1e-4, "{}", all.max);
        let hour = s.min_max_avg(now, 3600, 0, 1, LPP_VOLTAGE);
        assert!((hour.min - 3.308).abs() < 1e-4 && hour.max == all.max);
    }

    #[test]
    fn shift_keeps_the_age_and_zero_stays_unset() {
        let mut s = TimeSeries::<4>::new(300);
        s.shift(1000);
        assert_eq!(s.last_ts, 0);
        s.record(T0, 3.9);
        s.shift(5000);
        let m = s.min_max_avg(T0 + 5000 + 10, 20, 0, 1, LPP_VOLTAGE);
        assert_eq!(m.max, 3.9);
        s.shift(-i64::from(u32::MAX));
        assert_eq!(s.last_ts, 1);
    }

    #[test]
    fn put_rounded_matches_the_lpp_scale() {
        let mut b = [0u8; 4];
        assert_eq!(put_rounded(&mut b, 3.85, LPP_VOLTAGE), 2);
        assert_eq!(b[..2], 385u16.to_be_bytes());
        // Rounds to nearest, not down: 3.846 V is 385.
        assert_eq!(put_rounded(&mut b, 3.846, LPP_VOLTAGE), 2);
        assert_eq!(b[..2], 385u16.to_be_bytes());
        // Signed types use two's complement.
        assert_eq!(put_rounded(&mut b, -1.5, LPP_TEMPERATURE), 2);
        assert_eq!(b[..2], (-15i16).to_be_bytes());
        // NaN is 0; a short buffer writes nothing.
        assert_eq!(put_rounded(&mut b, f32::NAN, LPP_VOLTAGE), 2);
        assert_eq!(b[..2], [0, 0]);
        assert_eq!(put_rounded(&mut b[..1], 1.0, LPP_VOLTAGE), 0);
    }
}
