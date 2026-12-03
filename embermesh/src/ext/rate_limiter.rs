//! Fixed-window rate limiter for repeaters (`helpers/RateLimiter.h`).

/// Allows at most `maximum` events per `secs`-second window. Times are UNIX seconds (wrapping).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RateLimiter {
    maximum: u16,
    secs: u32,
    start: u32,
    count: u16,
}

impl RateLimiter {
    /// A limiter allowing `maximum` events per `secs` seconds.
    pub const fn new(maximum: u16, secs: u32) -> Self {
        Self {
            maximum,
            secs,
            start: 0,
            count: 0,
        }
    }

    /// Books one event at `now`; `false` means it is over the limit.
    pub fn allow(&mut self, now: u32) -> bool {
        if now < self.start.wrapping_add(self.secs) {
            // Saturating: the C++ counter would wrap after 65535 denials and re-admit.
            self.count = self.count.saturating_add(1);
            self.count <= self.maximum
        } else {
            self.start = now;
            self.count = 1;
            true
        }
    }

    /// Whether the window holding `now` has reached its maximum, so [`allow`](Self::allow) would
    /// deny. Counts nothing (ZephCore `RateLimiter::blocked`).
    pub fn blocked(&self, now: u32) -> bool {
        now < self.start.wrapping_add(self.secs) && self.count >= self.maximum
    }

    /// Moves the window with a wall-clock step of `delta` seconds, so a step neither wedges it
    /// shut (backward) nor ends it early (forward). The start saturates at 0 and `u32::MAX`.
    pub fn shift(&mut self, delta: i64) {
        if self.count == 0 {
            return; // no window open
        }
        let s = i64::from(self.start).saturating_add(delta);
        self.start = u32::try_from(s.max(0)).unwrap_or(u32::MAX);
    }

    /// Forgets the current window.
    pub fn reset(&mut self) {
        self.start = 0;
        self.count = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// UNIT-RATE-001.
    #[test]
    fn unit_rate_001_window_threshold_expiry_reset() {
        let mut l = RateLimiter::new(2, 10);
        assert!(l.allow(100));
        assert!(l.allow(101));
        assert!(!l.allow(109));
        assert!(l.allow(110));
        assert!(l.allow(111));
        assert!(!l.allow(112));
        l.reset();
        assert!(l.allow(113));
        assert!(l.allow(114));
        assert!(!l.allow(115));
    }

    #[test]
    fn blocked_reports_a_spent_window_without_counting() {
        let mut l = RateLimiter::new(2, 10);
        assert!(!l.blocked(100), "fresh");
        assert!(l.allow(100));
        assert!(!l.blocked(101));
        assert!(l.allow(101));
        assert!(l.blocked(102), "maximum reached");
        assert!(l.blocked(109));
        assert!(!l.blocked(110), "window over");
        // blocked() books nothing: the window still allows its two events.
        assert!(l.allow(110));
        assert!(l.allow(111));
        assert!(l.blocked(111));
        l.reset();
        assert!(!l.blocked(112));
    }

    #[test]
    fn shift_moves_the_window_with_the_clock() {
        let mut l = RateLimiter::new(2, 180);
        l.shift(-1_000); // no window: nothing to move
        assert!(l.allow(1_000) && l.allow(1_001));
        assert!(l.blocked(1_002));
        // The clock steps back 500 s: the window follows it and stays shut for its rest.
        l.shift(-500);
        assert!(l.blocked(502) && l.blocked(679));
        assert!(!l.blocked(680));
        // Forward: the window does not end early.
        let mut f = RateLimiter::new(1, 180);
        assert!(f.allow(100));
        f.shift(10_000);
        assert!(f.blocked(10_150));
        assert!(!f.blocked(10_280));
        // Saturating at the ends.
        let mut z = RateLimiter::new(1, 180);
        assert!(z.allow(10));
        z.shift(-100);
        assert!(z.blocked(0) && z.blocked(179));
        assert!(!z.blocked(180));
    }

    #[test]
    fn denial_count_saturates_instead_of_readmitting() {
        let mut l = RateLimiter::new(1, 1_000_000);
        assert!(l.allow(5));
        for _ in 0..70_000 {
            assert!(!l.allow(6));
        }
    }
}
