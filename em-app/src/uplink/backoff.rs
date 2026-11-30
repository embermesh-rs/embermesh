//! Reconnect delay: 5 s, doubling to a 300 s ceiling.

/// First delay, in seconds.
const FIRST_SECS: u32 = 5;
/// Longest delay, in seconds.
const MAX_SECS: u32 = 300;

/// The reconnect delay sequence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Backoff {
    next: u32,
}

impl Backoff {
    /// Starts at the first delay.
    pub const fn new() -> Self {
        Self { next: FIRST_SECS }
    }

    /// The delay to wait now, in seconds; the one after it doubles, up to the ceiling.
    // Not an `Iterator`: the sequence is endless and `reset` rewinds it.
    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> u32 {
        let now = self.next;
        self.next = (now * 2).min(MAX_SECS);
        now
    }

    /// Goes back to the first delay (after a successful connect).
    pub fn reset(&mut self) {
        self.next = FIRST_SECS;
    }
}

impl Default for Backoff {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn doubles_from_5_to_300_and_stays() {
        let mut b = Backoff::new();
        let got: std::vec::Vec<u32> = (0..9).map(|_| b.next()).collect();
        assert_eq!(got, [5, 10, 20, 40, 80, 160, 300, 300, 300]);
    }

    #[test]
    fn reset_starts_over() {
        let mut b = Backoff::default();
        b.next();
        b.next();
        b.reset();
        assert_eq!(b.next(), 5);
        assert_eq!(b, {
            let mut c = Backoff::new();
            c.next();
            c
        });
    }

    #[test]
    fn never_overflows() {
        let mut b = Backoff::new();
        for _ in 0..10_000 {
            assert!(b.next() <= 300);
        }
    }
}
