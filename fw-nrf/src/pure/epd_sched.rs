//! When the e-paper takes its periodic full refresh.
//!
//! Partial refreshes leave faint ghosts, so after [`FULL_EVERY`] of them one full refresh (about
//! 2 s, flashing) clears the glass. It must not land while somebody is paging through the
//! screens: the UI is blind for its duration. It therefore waits until the buttons have been
//! quiet for [`IDLE_MS`], or the screen has gone to sleep (the front light is off), whichever
//! comes first. The count is only a lower bound: a due refresh stays due until it is done, so the
//! ghost-clearing guarantee holds however long the user keeps paging.
//!
//! Times are milliseconds on a wrapping `u32` clock.

/// Partial refreshes after which a full one is due.
pub const FULL_EVERY: u32 = 16;
/// How long without a button event counts as idle, milliseconds.
pub const IDLE_MS: u32 = 5_000;

/// Remembers the last button activity.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FullSchedule {
    last_activity: Option<u32>,
}

impl FullSchedule {
    /// A schedule that has seen no activity.
    pub const fn new() -> Self {
        Self {
            last_activity: None,
        }
    }

    /// A button event (or anything else that means somebody is using the device) at `now`.
    pub fn activity(&mut self, now: u32) {
        self.last_activity = Some(now);
    }

    /// Whether a full refresh should run now: `partials` partial refreshes have piled up since
    /// the last full one and the user is not navigating (`sleeping`: the screen is off).
    pub fn full_due(&self, partials: u32, now: u32, sleeping: bool) -> bool {
        if partials < FULL_EVERY {
            return false;
        }
        sleeping
            || self
                .last_activity
                .is_none_or(|t| now.wrapping_sub(t) >= IDLE_MS && (now.wrapping_sub(t) as i32) >= 0)
    }
}

/// The page shown after a burst of page moves (`+1` next, `-1` previous) that arrived while a
/// refresh was running: one redraw of the net result, not one per move. `total` pages, wrapping.
pub fn coalesced_page(idx: usize, total: usize, moves: impl IntoIterator<Item = i8>) -> usize {
    if total == 0 {
        return 0;
    }
    let net: i64 = moves.into_iter().map(i64::from).sum();
    let total = total as i64;
    (idx as i64 + net).rem_euclid(total) as usize
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nothing_is_due_below_the_count() {
        let s = FullSchedule::new();
        assert!(!s.full_due(0, 100_000, true));
        assert!(!s.full_due(FULL_EVERY - 1, 100_000, true));
    }

    #[test]
    fn due_when_idle_long_enough() {
        let mut s = FullSchedule::new();
        s.activity(1_000);
        assert!(!s.full_due(FULL_EVERY, 1_000 + IDLE_MS - 1, false));
        assert!(s.full_due(FULL_EVERY, 1_000 + IDLE_MS, false));
        assert!(s.full_due(FULL_EVERY + 5, 1_000 + IDLE_MS + 60_000, false));
    }

    #[test]
    fn never_due_while_the_user_keeps_paging() {
        let mut s = FullSchedule::new();
        // A press every 2 s for a minute, with plenty of partials piled up.
        for t in (0..60_000).step_by(2_000) {
            s.activity(t);
            assert!(!s.full_due(FULL_EVERY * 3, t + 1_999, false));
        }
        // It runs once the pressing stops.
        assert!(s.full_due(FULL_EVERY * 3, 58_000 + IDLE_MS, false));
    }

    #[test]
    fn due_at_once_when_the_screen_sleeps() {
        let mut s = FullSchedule::new();
        s.activity(10_000);
        assert!(!s.full_due(FULL_EVERY, 10_001, false));
        assert!(s.full_due(FULL_EVERY, 10_001, true));
    }

    #[test]
    fn no_activity_yet_counts_as_idle() {
        assert!(FullSchedule::new().full_due(FULL_EVERY, 0, false));
    }

    #[test]
    fn clock_wrap_is_handled() {
        let mut s = FullSchedule::new();
        s.activity(u32::MAX - 1_000);
        // 2 s later, across the wrap: still active.
        assert!(!s.full_due(FULL_EVERY, 999, false));
        // 5 s later: idle.
        assert!(s.full_due(FULL_EVERY, IDLE_MS - 1_001, false));
    }

    #[test]
    fn a_burst_of_moves_is_one_redraw_of_the_net_page() {
        // Three next presses and one previous, from page 2 of 12: page 4.
        assert_eq!(coalesced_page(2, 12, [1, 1, 1, -1]), 4);
        // Wraps both ways.
        assert_eq!(coalesced_page(11, 12, [1]), 0);
        assert_eq!(coalesced_page(0, 12, [-1]), 11);
        assert_eq!(coalesced_page(3, 12, [1; 12]), 3);
        // No moves, no pages.
        assert_eq!(coalesced_page(5, 12, []), 5);
        assert_eq!(coalesced_page(0, 0, [1, 1]), 0);
    }

    #[test]
    fn coalescing_matches_stepping_one_by_one() {
        let moves = [1i8, 1, -1, 1, -1, -1, -1, 1, 1, 1];
        let mut idx = 7;
        for m in moves {
            idx = if m > 0 {
                crate::pure::ui::next(idx, 12)
            } else {
                crate::pure::ui::prev(idx, 12)
            };
        }
        assert_eq!(coalesced_page(7, 12, moves), idx);
    }
}
