//! Forward-only wall clock (W6; DESIGN 3.3, `adapters/clock/ZephyrRTCClock.cpp`).
//!
//! UNIX seconds derived from a monotonic [`MillisClock`] plus an offset. [`TimeSource::Gps`],
//! [`TimeSource::ClockReboot`] and [`TimeSource::MeshConsensus`] (the role's mesh time sync,
//! decision 82) may step the time backwards; every other source gets
//! [`ClockError::BackwardStep`]. Every successful [`RtcClock::set`] also writes the hardware RTC
//! if a sink is present.

use core::cell::Cell;

use meshcore::time::{ClockError, MillisClock, RtcClock, TimeSource};

/// A battery-backed hardware RTC that mirrors the wall clock.
pub trait RtcSink {
    /// Persists `t` (UNIX seconds). Called after every accepted set.
    fn write(&mut self, t: u32);
}

/// Placeholder sink type for a [`WallClock`] without hardware RTC.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NoRtc;

impl RtcSink for NoRtc {
    fn write(&mut self, _t: u32) {}
}

/// Forward-only wall clock over a [`MillisClock`].
///
/// The time is advanced lazily from `millis()` on every read, so it must be read (or set) at
/// least once per 49.7 days or whole wraps of the millisecond counter are lost. The role's
/// housekeeping tick must therefore read it (for example `now()`) even when nothing needs the time.
#[derive(Debug)]
pub struct WallClock<M: MillisClock, S: RtcSink = NoRtc> {
    millis: M,
    sink: Option<S>,
    secs: Cell<u32>,
    rem_ms: Cell<u32>,
    last_ms: Cell<u32>,
}

impl<M: MillisClock> WallClock<M, NoRtc> {
    /// A clock at 0 (unset) without a hardware RTC.
    pub fn new(millis: M) -> Self {
        Self::build(millis, None, 0)
    }
}

impl<M: MillisClock, S: RtcSink> WallClock<M, S> {
    /// A clock at `initial` UNIX seconds that mirrors every accepted set to `sink`. `initial`
    /// (for example the hardware RTC's value read at boot) is not written back.
    pub fn with_sink(millis: M, sink: S, initial: u32) -> Self {
        Self::build(millis, Some(sink), initial)
    }

    fn build(millis: M, sink: Option<S>, initial: u32) -> Self {
        let now = millis.millis();
        Self {
            millis,
            sink,
            secs: Cell::new(initial),
            rem_ms: Cell::new(0),
            last_ms: Cell::new(now),
        }
    }

    /// The hardware RTC sink, if any.
    pub fn sink(&self) -> Option<&S> {
        self.sink.as_ref()
    }

    fn advance(&self) -> u32 {
        let now = self.millis.millis();
        let total = u64::from(self.rem_ms.get()) + u64::from(now.wrapping_sub(self.last_ms.get()));
        self.last_ms.set(now);
        self.rem_ms.set((total % 1000) as u32);
        self.secs
            .set(self.secs.get().wrapping_add((total / 1000) as u32));
        self.secs.get()
    }
}

impl<M: MillisClock, S: RtcSink> RtcClock for WallClock<M, S> {
    fn now(&self) -> u32 {
        self.advance()
    }

    fn set(&mut self, t: u32, src: TimeSource) -> Result<(), ClockError> {
        let current = self.advance();
        let may_step_back = matches!(
            src,
            TimeSource::Gps | TimeSource::ClockReboot | TimeSource::MeshConsensus
        );
        if t < current && !may_step_back {
            return Err(ClockError::BackwardStep);
        }
        self.secs.set(t);
        self.rem_ms.set(0);
        if let Some(sink) = self.sink.as_mut() {
            sink.write(t);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone, Copy)]
    struct Ms<'a>(&'a Cell<u32>);
    impl MillisClock for Ms<'_> {
        fn millis(&self) -> u32 {
            self.0.get()
        }
    }

    struct Rtc<'a>(&'a Cell<u32>, &'a Cell<u32>);
    impl RtcSink for Rtc<'_> {
        fn write(&mut self, t: u32) {
            self.0.set(t);
            self.1.set(self.1.get() + 1);
        }
    }

    #[test]
    fn counts_seconds_from_millis_across_counter_wrap() {
        let ms = Cell::new(u32::MAX - 500);
        let mut c = WallClock::new(Ms(&ms));
        c.set(1_000, TimeSource::Manual).unwrap();
        ms.set((u32::MAX - 500).wrapping_add(400));
        assert_eq!(c.now(), 1_000);
        ms.set((u32::MAX - 500).wrapping_add(1_600)); // wrapped past zero
        assert_eq!(c.now(), 1_001);
        ms.set((u32::MAX - 500).wrapping_add(1_999));
        assert_eq!(c.now(), 1_001);
        ms.set((u32::MAX - 500).wrapping_add(2_000));
        assert_eq!(c.now(), 1_002);
    }

    #[test]
    fn periodic_reads_keep_time_across_many_wraps() {
        let ms = Cell::new(0u32);
        let mut c = WallClock::new(Ms(&ms));
        c.set(1_000, TimeSource::Manual).unwrap();
        let step: u32 = 3_000_000_000; // under 49.7 days per read
        let mut total_ms: u64 = 0;
        for _ in 0..10 {
            ms.set(ms.get().wrapping_add(step));
            total_ms += u64::from(step);
            assert_eq!(c.now(), 1_000 + (total_ms / 1000) as u32);
        }
    }

    #[test]
    fn backward_step_refused_for_non_gps_sources() {
        let ms = Cell::new(0);
        let mut c = WallClock::new(Ms(&ms));
        c.set(1_000, TimeSource::Manual).unwrap();
        for src in [TimeSource::Rtc, TimeSource::Manual] {
            assert_eq!(c.set(999, src), Err(ClockError::BackwardStep));
            assert_eq!(c.now(), 1_000);
        }
        c.set(1_000, TimeSource::Manual).unwrap(); // equal is not backward
        c.set(2_000, TimeSource::MeshConsensus).unwrap();
        assert_eq!(c.now(), 2_000);
    }

    #[test]
    fn gps_and_clock_reboot_may_step_back() {
        let ms = Cell::new(0);
        let mut c = WallClock::new(Ms(&ms));
        c.set(5_000, TimeSource::Manual).unwrap();
        c.set(4_000, TimeSource::Gps).unwrap();
        assert_eq!(c.now(), 4_000);
        c.set(100, TimeSource::ClockReboot).unwrap();
        assert_eq!(c.now(), 100);
        // Mesh consensus steps back too (decision 82); the role's forward-only policy is the
        // sync's own.
        c.set(50, TimeSource::MeshConsensus).unwrap();
        assert_eq!(c.now(), 50);
    }

    #[test]
    fn elapsed_time_counts_against_a_backward_set() {
        let ms = Cell::new(0);
        let mut c = WallClock::new(Ms(&ms));
        c.set(1_000, TimeSource::Manual).unwrap();
        ms.set(10_000);
        assert_eq!(
            c.set(1_005, TimeSource::Manual),
            Err(ClockError::BackwardStep)
        );
        assert!(c.set(1_010, TimeSource::Manual).is_ok());
    }

    #[test]
    fn accepted_sets_write_the_rtc_and_refused_ones_do_not() {
        let ms = Cell::new(0);
        let (last, writes) = (Cell::new(0), Cell::new(0));
        let mut c = WallClock::with_sink(Ms(&ms), Rtc(&last, &writes), 500);
        assert_eq!((c.now(), writes.get()), (500, 0));
        c.set(900, TimeSource::Gps).unwrap();
        assert_eq!((last.get(), writes.get()), (900, 1));
        assert!(c.set(800, TimeSource::Manual).is_err());
        assert_eq!((last.get(), writes.get()), (900, 1));
        c.set(100, TimeSource::ClockReboot).unwrap();
        assert_eq!((last.get(), writes.get()), (100, 2));
        assert!(c.sink().is_some());
    }

    #[test]
    fn unique_time_composes() {
        let ms = Cell::new(0);
        let mut c = WallClock::new(Ms(&ms));
        c.set(100, TimeSource::Manual).unwrap();
        let mut u = meshcore::time::UniqueTime::new();
        assert_eq!(u.next(&c), 100);
        assert_eq!(u.next(&c), 101);
    }
}
