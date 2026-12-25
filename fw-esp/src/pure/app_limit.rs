//! How long an app has been at one thing, without the time the main thread took from it.
//!
//! An app runs only while the main thread is idle, and that thread can be busy for seconds (the
//! microSD card). So the firmware adds up the main thread's time in a [`Meter`], notes it when a
//! function of the app starts ([`Turn`]), and counts only the rest for the app.
//!
//! In the background the firmware makes an app wait before each call ([`Turn::rest`]). That is not the
//! app's own time either. By the clock it counts, so that a function which calls without end still ends.

/// The longest a function of the app may run without coming back, in its own time, ms.
pub const OWN_MS: u64 = 5_000;
/// The same by the clock, however busy the main thread was, ms.
pub const CLOCK_MS: u64 = 60_000;

/// Adds up the time the main thread is busy. All times are in microseconds since the start.
#[derive(Clone, Copy, Debug, Default)]
pub struct Meter {
    total: u64,
    /// When the stretch began that is not over yet.
    since: Option<u64>,
    /// The longest stretch that is over.
    longest: u64,
}

impl Meter {
    /// Nothing counted.
    pub const fn new() -> Self {
        Self {
            total: 0,
            since: None,
            longest: 0,
        }
    }

    /// The thread has work. Within a stretch this changes nothing.
    pub fn begin(&mut self, now: u64) {
        self.since.get_or_insert(now);
    }

    /// The thread has none and will sleep.
    pub fn end(&mut self, now: u64) {
        let before = self.total;
        self.total = self.busy(now);
        self.longest = self.longest.max(self.total - before);
        self.since = None;
    }

    /// The longest stretch that ended since the last call.
    pub fn take_longest(&mut self) -> u64 {
        core::mem::take(&mut self.longest)
    }

    /// The time it was busy until now, with the stretch that is not over.
    pub fn busy(&self, now: u64) -> u64 {
        let open = self.since.map_or(0, |s| now.saturating_sub(s));
        self.total.saturating_add(open)
    }
}

/// A function of the app that runs.
#[derive(Clone, Copy, Debug)]
pub struct Turn {
    began: u64,
    busy: u64,
    /// The time the firmware has made it rest.
    rested: u64,
    /// It rests.
    rests: Option<Rest>,
    /// What it has rested by the clock.
    slept: u64,
}

/// A rest that is not over.
#[derive(Clone, Copy, Debug)]
struct Rest {
    /// The time of its own before, with what it had rested.
    own: u64,
    since: u64,
}

impl Turn {
    /// It starts now.
    pub fn start(meter: &Meter, now: u64) -> Self {
        Self {
            began: now,
            busy: meter.busy(now),
            rested: 0,
            rests: None,
            slept: 0,
        }
    }

    /// Its time without the main thread's.
    fn own(&self, meter: &Meter, now: u64) -> u64 {
        let clock = now.saturating_sub(self.began);
        let taken = meter.busy(now).saturating_sub(self.busy);
        clock.saturating_sub(taken)
    }

    /// The firmware makes it rest from now on. Within a rest this changes nothing.
    pub fn rest(&mut self, meter: &Meter, now: u64) {
        let own = self.own(meter, now);
        self.rests.get_or_insert(Rest { own, since: now });
    }

    /// It goes on after a rest.
    pub fn go_on(&mut self, meter: &Meter, now: u64) {
        if let Some(rest) = self.rests.take() {
            let rested = self.own(meter, now).saturating_sub(rest.own);
            self.rested = self.rested.saturating_add(rested);
            let slept = now.saturating_sub(rest.since);
            self.slept = self.slept.saturating_add(slept);
        }
    }

    /// How long it has rested by the clock, in the rests that are over, ms.
    pub fn rested_ms(&self) -> u64 {
        self.slept / 1000
    }

    /// Whether it has run for too long.
    pub fn overdue(&self, meter: &Meter, now: u64) -> bool {
        let clock = now.saturating_sub(self.began);
        let own = self.rests.map_or_else(|| self.own(meter, now), |r| r.own);
        own.saturating_sub(self.rested) > OWN_MS * 1000 || clock > CLOCK_MS * 1000
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: u64 = 1_000_000;

    #[test]
    fn an_app_that_has_the_chip_ends_after_five_seconds() {
        let m = Meter::new();
        let t = Turn::start(&m, 7 * S);
        assert!(!t.overdue(&m, 12 * S));
        assert!(t.overdue(&m, 12 * S + 1));
        assert!(!t.overdue(&m, 0), "a clock that is behind");
    }

    #[test]
    fn the_main_threads_time_does_not_count() {
        let mut m = Meter::new();
        m.begin(0);
        m.end(3 * S);
        let t = Turn::start(&m, 4 * S);
        // Fifteen seconds of card work, looked at from within the work.
        m.begin(5 * S);
        m.begin(9 * S);
        assert_eq!(m.busy(20 * S), 18 * S);
        assert!(!t.overdue(&m, 20 * S));
        m.end(20 * S);
        m.end(21 * S);
        assert_eq!(m.busy(30 * S), 18 * S);
        assert_eq!((m.take_longest(), m.take_longest()), (15 * S, 0));
        // One second before the work, four after it.
        assert!(!t.overdue(&m, 24 * S));
        assert!(t.overdue(&m, 24 * S + 1));
    }

    #[test]
    fn a_function_that_starts_within_the_work() {
        let mut m = Meter::new();
        m.begin(S);
        let t = Turn::start(&m, 3 * S);
        assert!(!t.overdue(&m, 13 * S));
        m.end(13 * S);
        assert!(!t.overdue(&m, 18 * S));
        assert!(t.overdue(&m, 18 * S + 1));
    }

    #[test]
    fn many_short_stretches_add_up() {
        let mut m = Meter::new();
        let t = Turn::start(&m, 0);
        // Half of the time, in milliseconds.
        for ms in 0..9_998 {
            let now = ms * 1000;
            if ms % 2 == 0 {
                m.begin(now)
            } else {
                m.end(now)
            }
            assert!(!t.overdue(&m, now), "{ms}");
        }
        assert!(t.overdue(&m, 10_002 * 1000));
    }

    #[test]
    fn a_rest_is_not_the_apps_time() {
        let mut m = Meter::new();
        let mut t = Turn::start(&m, 0);
        // Four seconds of its own, a rest of twenty, in which the main thread works for three.
        t.rest(&m, 4 * S);
        t.rest(&m, 6 * S);
        m.begin(7 * S);
        assert!(!t.overdue(&m, 9 * S));
        m.end(10 * S);
        assert!(!t.overdue(&m, 24 * S));
        assert_eq!(t.rested_ms(), 0, "it is not over");
        t.go_on(&m, 24 * S);
        t.go_on(&m, 24 * S);
        assert_eq!(t.rested_ms(), 20_000, "by the clock");
        // One second is left.
        assert!(!t.overdue(&m, 25 * S));
        assert!(t.overdue(&m, 25 * S + 1));
    }

    #[test]
    fn a_function_that_calls_without_end_ends_by_the_clock_or_by_its_own_time() {
        let m = Meter::new();
        // Each call: a rest of a tenth of a second, and then so much work.
        let ends = |work: u64| {
            let (mut t, mut now) = (Turn::start(&m, 0), 0);
            while !t.overdue(&m, now) {
                t.rest(&m, now);
                now += 100_000;
                t.go_on(&m, now);
                now += work;
            }
            now
        };
        assert!((60 * S..61 * S).contains(&ends(1_000)));
        // Fifty times a tenth of its own.
        assert!((10 * S..11 * S).contains(&ends(100_000)));
    }

    #[test]
    fn a_count_that_is_wrong_does_not_switch_the_limit_off() {
        let mut m = Meter::new();
        let t = Turn::start(&m, 0);
        m.begin(0);
        assert!(!t.overdue(&m, 60 * S));
        assert!(t.overdue(&m, 60 * S + 1));
    }
}
