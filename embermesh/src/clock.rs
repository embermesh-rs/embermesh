//! Wall clock with slewed backward sets (`adapters/clock/ZephyrRTCClock.cpp`, `helpers/ClockSlew.h`).
//!
//! UNIX seconds derived from a monotonic [`MillisClock`] plus an offset. A set at or after the
//! current second steps the clock. A set to an earlier time is not refused and does not step back:
//! the clock is slewed, running at 11/12 speed until the lead is gone, so the time it shows never
//! decreases. That holds for every source but [`TimeSource::ClockReboot`] (and
//! [`TimeSource::Rtc`], the boot seed), which step to any time: `clkreboot` and the restore of
//! the retained clock after a reset. Peers keep the highest timestamp they saw from this node,
//! so a clock that stepped back by D seconds would have its adverts and logins refused for D
//! seconds; a slew never repeats or lowers a second already shown.
//!
//! A step is written to the hardware RTC sink if there is one. A slewing set is not: the sink
//! would get a time that is still ahead of the true one, and an earlier one than has been shown.
//! (The retained-RAM sink of the firmware is refreshed with the time shown after every role
//! step, so a reset in the middle of a slew restores the time shown and drops the lead left.)

use core::cell::Cell;

use meshcore::time::{ClockError, MillisClock, RtcClock, TimeSource};

/// A battery-backed hardware RTC that mirrors the wall clock.
pub trait RtcSink {
    /// Persists `t` (UNIX seconds). Called after every accepted set that steps the clock, not
    /// for one that slews it back.
    fn write(&mut self, t: u32);

    /// Told the source of every accepted set, stepped or slewed, before [`write`](Self::write)
    /// if that is called. The firmware's retained clock uses it to learn that the clock was set
    /// by hand. Does nothing by default.
    fn note_source(&mut self, _src: TimeSource) {}
}

/// Placeholder sink type for a [`WallClock`] without hardware RTC.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NoRtc;

impl RtcSink for NoRtc {
    fn write(&mut self, _t: u32) {}
}

/// The wall clock as an offset from uptime, in milliseconds, with the slew of a backward set
/// (ZephCore `ClockSlew`). Pure arithmetic: the caller supplies the uptime.
///
/// `wall = offset_ms + uptime - removed(uptime)`, where `removed` grows by 1 ms per
/// [`RATE_DIV`](Self::RATE_DIV) ms of uptime since the slew began, up to the lead. The sums wrap
/// modulo 2^64 (so the offset may stand for a negative number when the clock was set to a time
/// before the uptime) and the shown time itself is never negative. Unsigned arithmetic keeps the
/// 64-bit division on the one library routine the clock already used.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ClockSlew {
    offset_ms: u64,
    /// The backward correction of the current slew.
    lead_ms: u64,
    /// The uptime at which it began.
    start_ms: u64,
}

impl ClockSlew {
    /// A slew removes 1 ms per 12 ms of uptime: chrony's default maximum slew rate (83 333 ppm).
    /// A lead of 30 s is gone in 6 minutes, an hour in 12 hours. There is no cap on the lead.
    pub const RATE_DIV: u64 = 12;

    /// A clock at 0 with no slew.
    pub const fn new() -> Self {
        Self {
            offset_ms: 0,
            lead_ms: 0,
            start_ms: 0,
        }
    }

    fn removed(&self, up_ms: u64) -> u64 {
        ((up_ms - self.start_ms) / Self::RATE_DIV).min(self.lead_ms)
    }

    /// The time shown at uptime `up_ms`, in milliseconds since the epoch.
    pub fn now_ms(&self, up_ms: u64) -> u64 {
        self.offset_ms
            .wrapping_add(up_ms)
            .wrapping_sub(self.removed(up_ms))
    }

    /// The lead still to remove at uptime `up_ms`, in milliseconds (0: not slewing).
    pub fn remaining_ms(&self, up_ms: u64) -> u64 {
        self.lead_ms - self.removed(up_ms)
    }

    /// Steps to `target_ms` and ends any slew, whichever way that moves the time.
    pub fn step(&mut self, target_ms: u64, up_ms: u64) {
        self.offset_ms = target_ms.wrapping_sub(up_ms);
        self.lead_ms = 0;
    }

    /// Steps to `target_s` when it is not before the current second (or when `may_slew` is false),
    /// else (re)starts a slew to it from the time shown now. Returns true when slewing. A set
    /// during a slew starts from the time shown at that moment: an earlier one restarts the slew
    /// towards it, a later one steps and ends it.
    pub fn set(&mut self, target_s: u32, up_ms: u64, may_slew: bool) -> bool {
        let now = self.now_ms(up_ms);
        let target = u64::from(target_s) * 1000;
        // `target_s` is not before the current second (`now / 1000`), without a division.
        if !may_slew || now < target + 1000 {
            self.step(target, up_ms);
            return false;
        }
        self.offset_ms = now.wrapping_sub(up_ms);
        self.lead_ms = now - target;
        self.start_ms = up_ms;
        true
    }
}

/// Wall clock over a [`MillisClock`], slewing backward sets (see the module documentation).
///
/// The time is advanced lazily from `millis()` on every read, so it must be read (or set) at
/// least once per 49.7 days or whole wraps of the millisecond counter are lost. The role's
/// housekeeping tick must therefore read it (for example `now()`) even when nothing needs the time.
#[derive(Debug)]
pub struct WallClock<M: MillisClock, S: RtcSink = NoRtc> {
    millis: M,
    sink: Option<S>,
    /// Milliseconds counted since the clock was built, past the wrap of the 32-bit counter.
    up_ms: Cell<u64>,
    last_ms: Cell<u32>,
    slew: Cell<ClockSlew>,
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
        let mut slew = ClockSlew::new();
        slew.step(u64::from(initial) * 1000, 0);
        Self {
            millis,
            sink,
            up_ms: Cell::new(0),
            last_ms: Cell::new(now),
            slew: Cell::new(slew),
        }
    }

    /// The hardware RTC sink, if any.
    pub fn sink(&self) -> Option<&S> {
        self.sink.as_ref()
    }

    /// Counts the milliseconds since the last call and returns the uptime.
    fn tick(&self) -> u64 {
        let now = self.millis.millis();
        let delta = now.wrapping_sub(self.last_ms.get());
        self.last_ms.set(now);
        let up = self.up_ms.get() + u64::from(delta);
        self.up_ms.set(up);
        up
    }

    fn advance(&self) -> u32 {
        let up = self.tick();
        // Seconds past `u32::MAX` wrap, as they always did.
        (self.slew.get().now_ms(up) / 1000) as u32
    }

    /// Milliseconds of backward correction still to remove; 0 when the clock is not slewing.
    pub fn slew_remaining_ms(&self) -> u32 {
        let up = self.tick();
        u32::try_from(self.slew.get().remaining_ms(up)).unwrap_or(u32::MAX)
    }
}

impl<M: MillisClock, S: RtcSink> RtcClock for WallClock<M, S> {
    fn now(&self) -> u32 {
        self.advance()
    }

    /// Steps to `t`, or slews to it when it is earlier than the time shown.
    /// [`TimeSource::ClockReboot`] and [`TimeSource::Rtc`] always step. The only refusal is
    /// [`ClockError::BackwardStep`] for an earlier time from [`TimeSource::MeshConsensus`] while
    /// a slew is running; the clock is then left as it was.
    fn set(&mut self, t: u32, src: TimeSource) -> Result<(), ClockError> {
        let up = self.tick();
        let mut slew = self.slew.get();
        // `ClockReboot` and `Rtc` step to any time; every other source slews back.
        let may_slew = !matches!(src, TimeSource::ClockReboot | TimeSource::Rtc);
        let was_slewing = slew.remaining_ms(up) > 0;
        let slewing = slew.set(t, up, may_slew);
        // A neighbours' vote for an earlier time does not extend a slew that is running: a
        // trusted source's set can, the mesh cannot (it could keep the clock slewing for good).
        if slewing && was_slewing && src == TimeSource::MeshConsensus {
            return Err(ClockError::BackwardStep);
        }
        self.slew.set(slew);
        if let Some(sink) = self.sink.as_mut() {
            sink.note_source(src);
            if !slewing {
                sink.write(t);
            }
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

    // ---- ClockSlew (ports of ZephCore tests/unit/clock_slew_tests.cpp) ----

    /// The time shown never decreases over `[from, to]` uptime, sampled every millisecond.
    fn monotonic(c: &ClockSlew, from: u64, to: u64) -> bool {
        let mut last = c.now_ms(from);
        for up in from + 1..=to {
            let now = c.now_ms(up);
            if now < last {
                return false;
            }
            last = now;
        }
        true
    }

    #[test]
    fn slew_forward_sets_step_the_clock() {
        let mut c = ClockSlew::new();
        assert!(!c.set(2_000_000, 5_000, true));
        assert_eq!(c.now_ms(5_000), 2_000_000_000);
        assert!(!c.set(2_000_100, 6_000, true));
        assert_eq!(c.now_ms(6_000), 2_000_100_000);
        assert_eq!(c.remaining_ms(6_000), 0);
    }

    #[test]
    fn slew_a_set_to_the_current_second_steps_without_a_slew() {
        let mut c = ClockSlew::new();
        c.step(2_000_000_700, 0); // shows 2000000.700 s
        assert!(!c.set(2_000_000, 0, true));
        assert_eq!(c.now_ms(0), 2_000_000_000);
        assert_eq!(c.remaining_ms(0), 0);
    }

    #[test]
    fn slew_an_earlier_time_runs_at_eleven_twelfths_and_never_goes_back() {
        let mut c = ClockSlew::new();
        c.step(2_000_000_000, 0);
        let up = 100_000; // shows 2000100.000 s
        assert!(c.set(2_000_040, up, true)); // 60 s lead
        assert_eq!(c.now_ms(up), 2_000_100_000); // nothing moved back
        assert_eq!(c.remaining_ms(up), 60_000);
        assert_eq!(c.now_ms(up + 12_000) - c.now_ms(up), 11_000);
        assert!(monotonic(&c, up, up + 720_000 + 5_000));
        assert_eq!(c.remaining_ms(up + 720_000), 0); // 60 s gone after 12 minutes
        assert_eq!(c.now_ms(up + 720_000), 2_000_040_000 + 720_000);
        // Full speed again.
        assert_eq!(c.now_ms(up + 730_000) - c.now_ms(up + 720_000), 10_000);
    }

    #[test]
    fn slew_a_new_set_during_a_slew_starts_from_the_time_shown() {
        let mut c = ClockSlew::new();
        c.step(2_000_000_000, 0);
        assert!(c.set(1_999_700, 0, true)); // 300 s lead
        let up = 60_000; // 5 s removed so far
        let shown = c.now_ms(up);
        assert_eq!(shown, 2_000_055_000);
        assert!(c.set(2_000_050, up, true)); // retarget: 5 s lead from the time shown
        assert_eq!(c.now_ms(up), shown);
        assert_eq!(c.remaining_ms(up), 5_000);
        assert!(monotonic(&c, up, up + 70_000));
        assert_eq!(c.remaining_ms(up + 60_000), 0);
    }

    #[test]
    fn slew_a_forward_set_during_a_slew_ends_it_with_a_step() {
        let mut c = ClockSlew::new();
        c.step(2_000_000_000, 0);
        assert!(c.set(1_999_000, 0, true));
        assert!(!c.set(2_000_010, 1_000, true));
        assert_eq!(c.remaining_ms(1_000), 0);
        assert_eq!(c.now_ms(1_000), 2_000_010_000);
        assert_eq!(c.now_ms(2_000), 2_000_011_000);
    }

    #[test]
    fn slew_whole_seconds_shown_never_decrease() {
        let mut c = ClockSlew::new();
        c.step(2_000_000_999, 0);
        assert!(c.set(1_999_999, 0, true));
        let mut last = c.now_ms(0) / 1000;
        for up in 1..=30_000 {
            let s = c.now_ms(up) / 1000;
            assert!(s >= last);
            last = s;
        }
    }

    #[test]
    fn slew_has_no_cap_on_the_lead() {
        let mut c = ClockSlew::new();
        c.step(4_000_000_000_000, 0);
        assert!(c.set(1, 0, true));
        assert_eq!(c.remaining_ms(0), 4_000_000_000_000 - 1_000);
        assert_eq!(c.now_ms(12_000), 4_000_000_000_000 + 11_000);
    }

    // ---- WallClock ----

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
    fn an_earlier_time_is_slewed_for_every_source() {
        for src in [
            TimeSource::Manual,
            TimeSource::Gps,
            TimeSource::MeshConsensus,
        ] {
            let ms = Cell::new(0);
            let mut c = WallClock::new(Ms(&ms));
            c.set(1_000, TimeSource::Manual).unwrap();
            assert_eq!(c.set(999, src), Ok(()), "{src:?}");
            assert_eq!(c.now(), 1_000, "{src:?}: nothing moves back");
            assert_eq!(c.slew_remaining_ms(), 1_000, "{src:?}");
        }
        let ms = Cell::new(0);
        let mut c = WallClock::new(Ms(&ms));
        c.set(1_000, TimeSource::Manual).unwrap();
        // Equal is not backward.
        c.set(1_000, TimeSource::Manual).unwrap();
        assert_eq!(c.slew_remaining_ms(), 0);
    }

    #[test]
    fn the_mesh_cannot_extend_a_running_slew() {
        let ms = Cell::new(0);
        let mut c = WallClock::new(Ms(&ms));
        c.set(10_000, TimeSource::Manual).unwrap();
        // Idle: a mesh verdict for an earlier time slews like any other.
        c.set(9_990, TimeSource::MeshConsensus).unwrap();
        assert_eq!(c.slew_remaining_ms(), 10_000);
        // Running: another earlier verdict is refused and changes nothing...
        ms.set(12_000);
        let shown = c.now();
        assert_eq!(
            c.set(9_000, TimeSource::MeshConsensus),
            Err(ClockError::BackwardStep)
        );
        assert_eq!((c.now(), c.slew_remaining_ms()), (shown, 9_000));
        // ...while a trusted source still retargets it, and a later mesh time steps.
        c.set(9_000, TimeSource::Gps).unwrap();
        assert_eq!(c.slew_remaining_ms(), (shown - 9_000) * 1_000);
        c.set(shown + 100, TimeSource::MeshConsensus).unwrap();
        assert_eq!((c.now(), c.slew_remaining_ms()), (shown + 100, 0));
    }

    #[test]
    fn clock_reboot_and_rtc_step_back_at_once() {
        let ms = Cell::new(0);
        let mut c = WallClock::new(Ms(&ms));
        c.set(5_000, TimeSource::Manual).unwrap();
        c.set(100, TimeSource::ClockReboot).unwrap();
        assert_eq!(c.now(), 100);
        assert_eq!(c.slew_remaining_ms(), 0);
        c.set(5_000, TimeSource::Manual).unwrap();
        c.set(50, TimeSource::Rtc).unwrap();
        assert_eq!(c.now(), 50);
        // A slew in progress is ended by a step.
        c.set(1_000, TimeSource::Manual).unwrap();
        c.set(500, TimeSource::Gps).unwrap();
        assert!(c.slew_remaining_ms() > 0);
        c.set(10, TimeSource::ClockReboot).unwrap();
        assert_eq!((c.now(), c.slew_remaining_ms()), (10, 0));
    }

    #[test]
    fn slew_progresses_at_eleven_twelfths_until_the_lead_is_gone() {
        let ms = Cell::new(0);
        let mut c = WallClock::new(Ms(&ms));
        c.set(10_000, TimeSource::Manual).unwrap();
        ms.set(20_000);
        assert_eq!(c.now(), 10_020);
        c.set(9_960, TimeSource::Manual).unwrap(); // 60 s ahead
        assert_eq!((c.now(), c.slew_remaining_ms()), (10_020, 60_000));
        // 12 s later 11 s have passed on the clock.
        ms.set(32_000);
        assert_eq!(c.now(), 10_031);
        assert_eq!(c.slew_remaining_ms(), 59_000);
        // 720 s after the set the lead is gone and the clock shows the target plus the time since.
        ms.set(20_000 + 720_000);
        assert_eq!(c.now(), 9_960 + 720);
        assert_eq!(c.slew_remaining_ms(), 0);
        ms.set(20_000 + 730_000);
        assert_eq!(c.now(), 9_960 + 730);
    }

    #[test]
    fn a_forward_set_during_a_slew_steps_and_ends_it() {
        let ms = Cell::new(0);
        let (last, writes) = (Cell::new(0), Cell::new(0));
        let mut c = WallClock::with_sink(Ms(&ms), Rtc(&last, &writes), 0);
        c.set(10_000, TimeSource::Manual).unwrap();
        c.set(9_000, TimeSource::Manual).unwrap(); // slewing
        ms.set(12_000); // one second removed
        assert_eq!(c.now(), 10_011);
        // A later time than the one shown: a step, and the slew is over.
        c.set(10_500, TimeSource::Manual).unwrap();
        assert_eq!((c.now(), c.slew_remaining_ms()), (10_500, 0));
        ms.set(13_000);
        assert_eq!(c.now(), 10_501);
        assert_eq!((last.get(), writes.get()), (10_500, 2));
        // The true time, still behind the time shown, restarts the slew from the time shown.
        c.set(10_000, TimeSource::Manual).unwrap();
        assert_eq!((c.now(), c.slew_remaining_ms()), (10_501, 501_000));
    }

    #[test]
    fn the_sink_hears_the_source_of_every_accepted_set() {
        struct Src<'a>(&'a Cell<Option<TimeSource>>, &'a Cell<u32>);
        impl RtcSink for Src<'_> {
            fn write(&mut self, _t: u32) {
                self.1.set(self.1.get() + 1);
            }
            fn note_source(&mut self, src: TimeSource) {
                self.0.set(Some(src));
            }
        }
        let ms = Cell::new(0);
        let (src, writes) = (Cell::new(None), Cell::new(0));
        let mut c = WallClock::with_sink(Ms(&ms), Src(&src, &writes), 0);
        c.set(10_000, TimeSource::Gps).unwrap();
        assert_eq!((src.get(), writes.get()), (Some(TimeSource::Gps), 1));
        // A slew is not written, but its source is told.
        c.set(9_000, TimeSource::Manual).unwrap();
        assert_eq!((src.get(), writes.get()), (Some(TimeSource::Manual), 1));
        // A refused set tells nothing.
        assert_eq!(
            c.set(8_000, TimeSource::MeshConsensus),
            Err(ClockError::BackwardStep)
        );
        assert_eq!(src.get(), Some(TimeSource::Manual));
    }

    #[test]
    fn the_time_shown_never_decreases_through_a_slew_and_new_sets() {
        let ms = Cell::new(0);
        let mut c = WallClock::new(Ms(&ms));
        c.set(1_800_000_000, TimeSource::Manual).unwrap();
        let mut last = c.now();
        let mut t = 0u32;
        let sets: [(u32, u32, TimeSource); 4] = [
            (10_000, 1_799_999_000, TimeSource::Manual),
            (400_000, 1_799_999_500, TimeSource::Gps),
            (900_000, 1_799_999_000, TimeSource::Manual),
            (1_500_000, 1_800_001_000, TimeSource::Manual),
        ];
        let mut next = 0;
        while t < 3_000_000 {
            t += 100;
            ms.set(t);
            if next < sets.len() && t >= sets[next].0 {
                c.set(sets[next].1, sets[next].2).unwrap();
                next += 1;
            }
            let now = c.now();
            assert!(now >= last, "went back at {t} ms: {last} -> {now}");
            last = now;
        }
        assert_eq!(next, sets.len());
    }

    #[test]
    fn unique_timestamps_stay_above_what_was_sent_through_a_slew() {
        let ms = Cell::new(0);
        let mut c = WallClock::new(Ms(&ms));
        c.set(1_800_000_000, TimeSource::Manual).unwrap();
        let mut u = meshcore::time::UniqueTime::new();
        let mut sent = u.next(&c);
        c.set(1_799_999_990, TimeSource::Manual).unwrap(); // 10 s slew
        // A timestamp every 250 ms for two minutes, across the slew and after it.
        for t in (250..120_000).step_by(250) {
            ms.set(t);
            let ts = u.next(&c);
            assert!(ts > sent, "{ts} not above {sent} at {t} ms");
            sent = ts;
        }
    }

    #[test]
    fn elapsed_time_counts_against_an_earlier_set() {
        let ms = Cell::new(0);
        let mut c = WallClock::new(Ms(&ms));
        c.set(1_000, TimeSource::Manual).unwrap();
        ms.set(10_000);
        // 1005 is before the 1010 shown: slewed, not a step.
        c.set(1_005, TimeSource::Manual).unwrap();
        assert_eq!(c.slew_remaining_ms(), 5_000);
        // 1010 is the second shown: a step.
        let mut d = WallClock::new(Ms(&ms));
        d.set(1_000, TimeSource::Manual).unwrap();
        ms.set(20_000);
        d.set(1_010, TimeSource::Manual).unwrap();
        assert_eq!(d.slew_remaining_ms(), 0);
    }

    #[test]
    fn steps_write_the_rtc_and_slews_do_not() {
        let ms = Cell::new(0);
        let (last, writes) = (Cell::new(0), Cell::new(0));
        let mut c = WallClock::with_sink(Ms(&ms), Rtc(&last, &writes), 500);
        assert_eq!((c.now(), writes.get()), (500, 0));
        c.set(900, TimeSource::Gps).unwrap();
        assert_eq!((last.get(), writes.get()), (900, 1));
        // Earlier: slewed, and the chip never gets a time that is still ahead.
        c.set(800, TimeSource::Manual).unwrap();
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
