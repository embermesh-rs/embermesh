//! When the clock task asks the time server: at once for every new address lease, and after a
//! failed attempt again, 30 s later and then doubling up to 10 minutes, until one attempt of the
//! lease succeeds. While a broker slot still waits for a trusted clock (a token login refused
//! for want of one), or the role for a reading that confirms the last one, it keeps asking on the
//! same schedule even after a success, so a reading the role did not trust is followed by
//! another.
//!
//! The clock task records the first attempt of each lease whatever its outcome (the connectors
//! wait for that one only, so a failing server never holds the brokers back); the retries run
//! behind it.

/// The wait after the first attempt of a lease, seconds.
pub const RETRY_FIRST_S: u32 = 30;
/// The longest wait between attempts, seconds.
pub const RETRY_MAX_S: u32 = 600;

/// The retry schedule of one clock task. All zero is "no lease seen yet".
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SntpRetry {
    /// The lease the attempts so far were for (0: none yet).
    lease: u32,
    /// An attempt of this lease succeeded.
    ok: bool,
    /// The wait after the next attempt, seconds (0 before the first).
    wait_s: u32,
    /// When the next attempt is due (monotonic ms), once one was made for the lease.
    due_ms: Option<u64>,
}

impl SntpRetry {
    /// No lease seen yet.
    pub const fn new() -> Self {
        Self {
            lease: 0,
            ok: false,
            wait_s: 0,
            due_ms: None,
        }
    }

    /// Whether to ask the time server now (`now_ms`, monotonic), with `lease` the current
    /// address lease (0: none yet) and `clock_wanted` whether a broker slot waits for a trusted
    /// clock or the role for a reading that confirms the last one.
    pub fn due(&self, lease: u32, now_ms: u64, clock_wanted: bool) -> bool {
        if lease == 0 {
            return false;
        }
        if lease != self.lease {
            return true;
        }
        match self.due_ms {
            Some(t) => now_ms >= t && (!self.ok || clock_wanted),
            None => true,
        }
    }

    /// Records an attempt for `lease` that ended at `now_ms`, and whether it gave a time.
    pub fn record(&mut self, lease: u32, now_ms: u64, ok: bool) {
        if lease != self.lease {
            *self = Self {
                lease,
                ..Self::new()
            };
        }
        self.ok |= ok;
        self.wait_s = match self.wait_s {
            0 => RETRY_FIRST_S,
            w => w.saturating_mul(2).min(RETRY_MAX_S),
        };
        self.due_ms = Some(now_ms.saturating_add(u64::from(self.wait_s) * 1000));
    }

    /// The wait after the last attempt, seconds (0 before the first of the lease).
    pub fn wait_s(&self) -> u32 {
        self.wait_s
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The times of the attempts over `until_ms`, polled every 250 ms, with `ok` deciding each
    /// attempt's outcome by its index.
    fn attempts(until_ms: u64, wanted: bool, ok: impl Fn(usize) -> bool) -> std::vec::Vec<u64> {
        let mut r = SntpRetry::new();
        let mut at = std::vec::Vec::new();
        let mut t = 0;
        while t <= until_ms {
            if r.due(1, t, wanted) {
                let i = at.len();
                at.push(t);
                r.record(1, t, ok(i));
            }
            t += 250;
        }
        at
    }

    #[test]
    fn nothing_before_a_lease() {
        let r = SntpRetry::new();
        assert!(!r.due(0, 0, true));
        assert!(!r.due(0, u64::MAX, false));
        assert_eq!(r, SntpRetry::default());
    }

    #[test]
    fn a_success_is_the_only_attempt_of_the_lease() {
        assert_eq!(attempts(3_600_000, false, |_| true), [0]);
    }

    #[test]
    fn failures_back_off_from_30_s_doubling_to_10_min() {
        let at = attempts(3_600_000, false, |_| false);
        let gaps: std::vec::Vec<u64> = at.windows(2).map(|w| (w[1] - w[0]) / 1000).collect();
        assert_eq!(gaps[..6], [30, 60, 120, 240, 480, 600]);
        assert!(gaps[6..].iter().all(|&g| g == 600), "{gaps:?}");
    }

    #[test]
    fn the_retries_stop_at_the_first_success() {
        // Fails twice, then succeeds.
        let at = attempts(3_600_000, false, |i| i >= 2);
        assert_eq!(at, [0, 30_000, 90_000]);
    }

    #[test]
    fn a_slot_waiting_for_a_clock_keeps_it_asking() {
        let at = attempts(1_000_000, true, |_| true);
        let gaps: std::vec::Vec<u64> = at.windows(2).map(|w| (w[1] - w[0]) / 1000).collect();
        assert_eq!(gaps[..5], [30, 60, 120, 240, 480]);
        // Once nobody waits, a success ends it.
        let mut r = SntpRetry::new();
        r.record(1, 0, true);
        assert!(r.due(1, 30_000, true));
        assert!(!r.due(1, 30_000, false));
    }

    #[test]
    fn a_new_lease_asks_at_once_and_starts_over() {
        let mut r = SntpRetry::new();
        assert!(r.due(1, 0, false));
        r.record(1, 0, false);
        r.record(1, 30_000, false);
        assert_eq!(r.wait_s(), 60);
        assert!(!r.due(1, 31_000, false));
        // The link dropped and came back with a new lease.
        assert!(r.due(2, 31_000, false));
        r.record(2, 31_000, false);
        assert_eq!(r.wait_s(), RETRY_FIRST_S);
        assert!(!r.due(2, 60_000, false));
        assert!(r.due(2, 61_000, false));
    }

    #[test]
    fn late_clocks_saturate() {
        let mut r = SntpRetry::new();
        r.record(7, u64::MAX - 5, false);
        assert!(!r.due(7, u64::MAX - 1, false));
        assert!(r.due(7, u64::MAX, false));
    }
}
