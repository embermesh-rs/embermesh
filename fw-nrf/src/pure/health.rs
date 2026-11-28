//! Decides when a run counts as healthy: the mesh heartbeat has moved, with no gap longer than a
//! limit, for a minimum time. Pure.

/// Tracks the heartbeat across board-task ticks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HealthyRun {
    last_beat: u32,
    /// When the heartbeat last moved.
    last_move_ms: u64,
    /// Start of the current unbroken stretch.
    since_ms: u64,
    max_gap_ms: u64,
    need_ms: u64,
    done: bool,
}

impl HealthyRun {
    /// Starts watching at `now_ms` with the heartbeat at `beat`: a gap above `max_gap_ms`
    /// restarts the stretch; `need_ms` of unbroken stretch is healthy.
    pub const fn new(now_ms: u64, beat: u32, max_gap_ms: u64, need_ms: u64) -> Self {
        Self {
            last_beat: beat,
            last_move_ms: now_ms,
            since_ms: now_ms,
            max_gap_ms,
            need_ms,
            done: false,
        }
    }

    /// Looks at the heartbeat at `now_ms`. Returns `true` exactly once, when the run turns
    /// healthy.
    pub fn observe(&mut self, now_ms: u64, beat: u32) -> bool {
        if self.done {
            return false;
        }
        if beat != self.last_beat {
            // A move after too long a silence starts a new stretch at that move.
            if now_ms.saturating_sub(self.last_move_ms) > self.max_gap_ms {
                self.since_ms = now_ms;
            }
            self.last_beat = beat;
            self.last_move_ms = now_ms;
        } else if now_ms.saturating_sub(self.last_move_ms) > self.max_gap_ms {
            // Still silent past the limit: the stretch is broken now.
            self.since_ms = now_ms;
            self.last_move_ms = now_ms;
        }
        if now_ms.saturating_sub(self.since_ms) >= self.need_ms
            && now_ms.saturating_sub(self.last_move_ms) <= self.max_gap_ms
        {
            self.done = true;
            return true;
        }
        false
    }
}

#[cfg(all(test, not(target_os = "none")))]
mod tests {
    use super::*;

    const GAP: u64 = 25_000;
    const NEED: u64 = 60_000;

    #[test]
    fn healthy_after_a_minute_of_beats_once() {
        let mut h = HealthyRun::new(0, 0, GAP, NEED);
        let mut fired = std::vec::Vec::new();
        for i in 1..=20u64 {
            if h.observe(i * 5_000, i as u32) {
                fired.push(i * 5_000);
            }
        }
        assert_eq!(fired, [60_000]);
    }

    #[test]
    fn a_stalled_heartbeat_never_turns_healthy() {
        let mut h = HealthyRun::new(0, 7, GAP, NEED);
        for i in 1..=100u64 {
            assert!(!h.observe(i * 5_000, 7));
        }
    }

    #[test]
    fn a_long_gap_restarts_the_clock() {
        let mut h = HealthyRun::new(0, 0, GAP, NEED);
        assert!(!h.observe(10_000, 1));
        assert!(!h.observe(20_000, 1));
        assert!(!h.observe(40_000, 1)); // 30 s without a beat: the stretch restarts at 40 s
        assert!(!h.observe(60_000, 2));
        assert!(!h.observe(80_000, 3));
        assert!(h.observe(100_000, 4));
    }

    #[test]
    fn idle_ticks_inside_the_gap_do_not_break_the_run() {
        // The mesh loop beats every 10 s while the board task looks every 5 s.
        let mut h = HealthyRun::new(0, 0, GAP, NEED);
        let mut beat = 0;
        let mut healthy = false;
        for i in 1..=14u64 {
            if i % 2 == 0 {
                beat += 1;
            }
            healthy |= h.observe(i * 5_000, beat);
        }
        assert!(healthy);
    }
}
