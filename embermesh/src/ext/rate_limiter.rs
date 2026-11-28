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
    fn denial_count_saturates_instead_of_readmitting() {
        let mut l = RateLimiter::new(1, 1_000_000);
        assert!(l.allow(5));
        for _ in 0..70_000 {
            assert!(!l.allow(6));
        }
    }
}
