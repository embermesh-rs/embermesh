//! The pause between flash writes of a background update.
//!
//! Erasing or programming the flash runs in a critical section with the cache off: the radio,
//! BLE, WiFi and the display all wait meanwhile. A background update therefore leaves at least
//! [`MIN_GAP_MS`] between the end of one such section and the start of the next, so the rest of
//! the node keeps up while the slot fills.

/// Shortest time between two flash critical sections, in milliseconds.
pub const MIN_GAP_MS: u64 = 100;

/// Spaces flash critical sections at least [`MIN_GAP_MS`] apart. Times are milliseconds of a
/// monotonic clock.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FlashPacer {
    last_end: Option<u64>,
}

impl FlashPacer {
    /// A pacer that has seen no section yet: the first may start at once.
    pub const fn new() -> Self {
        Self { last_end: None }
    }

    /// How long to wait at `now` before the next section may start (0: start now). A clock that
    /// reads earlier than the last section's end waits the whole gap.
    pub fn wait_ms(&self, now: u64) -> u64 {
        match self.last_end {
            None => 0,
            Some(end) if now < end => MIN_GAP_MS,
            Some(end) => MIN_GAP_MS.saturating_sub(now - end),
        }
    }

    /// Whether the next section may start at `now`.
    pub fn ready(&self, now: u64) -> bool {
        self.wait_ms(now) == 0
    }

    /// Records that a section ended at `now`.
    pub fn section_done(&mut self, now: u64) {
        self.last_end = Some(now);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_section_starts_at_once() {
        let p = FlashPacer::new();
        assert!(p.ready(0));
        assert_eq!(p.wait_ms(12345), 0);
        assert_eq!(p, FlashPacer::default());
    }

    #[test]
    fn sections_are_at_least_the_gap_apart() {
        let mut p = FlashPacer::new();
        p.section_done(1000);
        assert_eq!(p.wait_ms(1000), 100);
        assert_eq!(p.wait_ms(1040), 60);
        assert_eq!(p.wait_ms(1099), 1);
        assert!(!p.ready(1099));
        assert!(p.ready(1100));
        assert_eq!(p.wait_ms(5000), 0);
        // The gap counts from the end of the latest section.
        p.section_done(5000);
        assert_eq!(p.wait_ms(5010), 90);
    }

    #[test]
    fn a_clock_that_went_back_waits_the_whole_gap() {
        let mut p = FlashPacer::new();
        p.section_done(1000);
        assert_eq!(p.wait_ms(999), MIN_GAP_MS);
        assert_eq!(p.wait_ms(0), MIN_GAP_MS);
    }

    #[test]
    fn no_overflow_at_the_ends_of_the_clock() {
        let mut p = FlashPacer::new();
        p.section_done(u64::MAX - 10);
        assert_eq!(p.wait_ms(u64::MAX), 90);
        p.section_done(0);
        assert_eq!(p.wait_ms(u64::MAX), 0);
    }
}
