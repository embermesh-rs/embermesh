//! Replay protection shared by the server roles: the lazy flush of the ACL timestamp sidecar and
//! the admin clock floor.

use super::is_due;

/// The longest a changed client timestamp waits before the sidecar is written (10 minutes), to
/// keep flash wear low.
pub(crate) const TS_FLUSH_MS: u32 = 10 * 60 * 1000;

/// Whether client timestamps changed since the sidecar was last written, and when to write it.
/// All zero is "clean", so a role holding it can live in `.bss`.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct TsFlush {
    dirty: bool,
    due: Option<u32>,
}

impl TsFlush {
    /// Clean.
    pub(crate) const fn new() -> Self {
        Self {
            dirty: false,
            due: None,
        }
    }

    /// A client timestamp advanced at `now_ms`: dirty, and due [`TS_FLUSH_MS`] after the first
    /// change since the last write.
    pub(crate) fn note(&mut self, now_ms: u32) {
        self.dirty = true;
        self.due.get_or_insert(now_ms.wrapping_add(TS_FLUSH_MS));
    }

    /// Whether a write is wanted before a deliberate reboot or halt.
    pub(crate) fn is_dirty(&self) -> bool {
        self.dirty
    }

    /// Whether the flush is due now; the deadline is consumed (the next change re-arms it).
    pub(crate) fn take_due(&mut self, now_ms: u32) -> bool {
        if self.dirty && self.due.is_some_and(|t| is_due(now_ms, t)) {
            self.due = None;
            return true;
        }
        false
    }

    /// The flush deadline, for the role's wake-up.
    pub(crate) fn deadline(&self) -> Option<u32> {
        if self.dirty { self.due } else { None }
    }

    /// The sidecar was written.
    pub(crate) fn clear(&mut self) {
        *self = Self::new();
    }
}

/// How far ahead of the anchor plus uptime the clock may run before the floor stops following it
/// (crystal drift and rounding, in seconds).
const ANCHOR_SLACK_SECS: u32 = 600;

/// The wall clock as only a trusted source has set it: a manual or admin `time`, a companion
/// `clock sync`, GPS, or a retained clock that survived a warm reset. The mesh time sync never
/// moves it, so a neighbour cannot drag the floor forward and lock the admins out. All zero is
/// "no anchor", so a role holding it can live in `.bss`.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct ClockAnchor {
    set: bool,
    secs: u32,
    /// Milliseconds since the anchor, counted past the wrap of the 32-bit clock.
    since_ms: u64,
    last_ms: u32,
}

impl ClockAnchor {
    /// No anchor.
    pub(crate) const fn new() -> Self {
        Self {
            set: false,
            secs: 0,
            since_ms: 0,
            last_ms: 0,
        }
    }

    /// Anchors to `rtc_now` (UNIX seconds) at `now_ms`.
    pub(crate) fn set(&mut self, rtc_now: u32, now_ms: u32) {
        *self = Self {
            set: true,
            secs: rtc_now,
            since_ms: 0,
            last_ms: now_ms,
        };
    }

    /// Counts the time since the last call (call at least once per 49 days).
    pub(crate) fn tick(&mut self, now_ms: u32) {
        if self.set {
            self.since_ms += u64::from(now_ms.wrapping_sub(self.last_ms));
            self.last_ms = now_ms;
        }
    }

    /// The time now as a trusted source vouches for it: the wall clock, but no later than the
    /// anchor plus the time since. `None` with no anchor. What the uplink may sign with.
    pub(crate) fn trusted_now(&mut self, rtc_now: u32, now_ms: u32) -> Option<u32> {
        if !self.set {
            return None;
        }
        self.tick(now_ms);
        let up = u32::try_from(self.since_ms / 1000).unwrap_or(u32::MAX);
        Some(rtc_now.min(self.secs.saturating_add(up)))
    }

    /// The anchor plus the time since: where the anchored clock is now, whatever the wall
    /// clock says. `None` with no anchor.
    pub(crate) fn projected(&mut self, now_ms: u32) -> Option<u32> {
        if !self.set {
            return None;
        }
        self.tick(now_ms);
        let up = u32::try_from(self.since_ms / 1000).unwrap_or(u32::MAX);
        Some(self.secs.saturating_add(up))
    }

    /// The oldest admin timestamp accepted: `min(rtc_now, anchor + uptime + 600) - 3600`, or 0
    /// with no anchor (only the sidecar then protects against a replay).
    pub(crate) fn floor(&mut self, rtc_now: u32, now_ms: u32) -> u32 {
        if !self.set {
            return 0;
        }
        self.tick(now_ms);
        let up = u32::try_from(self.since_ms / 1000).unwrap_or(u32::MAX);
        let trusted = self
            .secs
            .saturating_add(up)
            .saturating_add(ANCHOR_SLACK_SECS);
        rtc_now
            .min(trusted)
            .saturating_sub(meshcore::acl::REPLAY_WINDOW_SECS)
    }
}

/// The newest timestamp an admin message must beat: the client's last one, or the clock floor.
pub(crate) fn admin_last(last_ts: u32, floor: u32) -> u32 {
    last_ts.max(floor)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flush_waits_ten_minutes_from_the_first_change() {
        let mut f = TsFlush::new();
        assert!(!f.take_due(u32::MAX) && f.deadline().is_none() && !f.is_dirty());
        f.note(1_000);
        f.note(500_000); // does not push the deadline
        assert!(f.is_dirty());
        assert_eq!(f.deadline(), Some(1_000 + TS_FLUSH_MS));
        assert!(!f.take_due(TS_FLUSH_MS));
        assert!(f.take_due(1_000 + TS_FLUSH_MS));
        assert!(f.deadline().is_none()); // consumed; still dirty until written
        assert!(f.is_dirty() && !f.take_due(u32::MAX));
        f.note(2_000_000);
        assert_eq!(f.deadline(), Some(2_000_000 + TS_FLUSH_MS));
        f.clear();
        assert!(!f.is_dirty() && f.deadline().is_none());
    }

    #[test]
    fn flush_deadline_survives_clock_wrap() {
        let mut f = TsFlush::new();
        f.note(u32::MAX - 10);
        assert!(f.take_due(TS_FLUSH_MS - 11));
    }

    #[test]
    fn admin_last_takes_the_larger() {
        assert_eq!(admin_last(5, 100), 100);
        assert_eq!(admin_last(500, 100), 500);
    }

    #[test]
    fn anchor_floor_follows_trusted_time_only() {
        let mut a = ClockAnchor::new();
        assert_eq!(a.floor(1_000_000, 0), 0, "no anchor, no floor");
        a.set(1_000_000, 5_000);
        assert_eq!(a.floor(1_000_000, 5_000), 1_000_000 - 3_600);
        // Uptime moves it, one second per second.
        assert_eq!(a.floor(1_000_100, 105_000), 1_000_100 - 3_600);
        // A clock pushed a year ahead (the mesh time sync) does not drag the floor along.
        let year = 365 * 86_400;
        assert_eq!(a.floor(1_000_100 + year, 105_000), 1_000_100 + 600 - 3_600);
        // A clock behind the anchor only lowers the floor.
        assert_eq!(a.floor(900_000, 105_000), 900_000 - 3_600);
        // Re-anchoring (a manual set) moves it.
        a.set(1_000_100 + year, 105_000);
        assert_eq!(a.floor(1_000_100 + year, 105_000), 1_000_100 + year - 3_600);
    }

    #[test]
    fn trusted_now_is_capped_at_the_anchor_plus_uptime() {
        let mut a = ClockAnchor::new();
        assert_eq!(a.trusted_now(1_000_000, 0), None, "no anchor");
        a.set(1_000_000, 5_000);
        assert_eq!(a.trusted_now(1_000_000, 5_000), Some(1_000_000));
        assert_eq!(a.trusted_now(1_000_010, 15_000), Some(1_000_010));
        // A clock pushed ahead (the mesh time sync) is not trusted past the anchor.
        assert_eq!(a.trusted_now(2_000_000, 25_000), Some(1_000_020));
        // A clock behind the anchor is taken as it is.
        assert_eq!(a.trusted_now(900_000, 25_000), Some(900_000));
    }

    #[test]
    fn projected_follows_the_anchor_not_the_wall_clock() {
        let mut a = ClockAnchor::new();
        assert_eq!(a.projected(0), None);
        a.set(1_000_000, 5_000);
        assert_eq!(a.projected(5_000), Some(1_000_000));
        assert_eq!(a.projected(65_000), Some(1_000_060));
    }

    #[test]
    fn anchor_counts_across_the_millisecond_wrap() {
        let mut a = ClockAnchor::new();
        a.set(2_000_000, u32::MAX - 1_000);
        a.tick(u32::MAX - 500);
        a.tick(4_000); // wrapped: 5 s since the anchor
        assert_eq!(a.floor(2_000_005, 4_000), 2_000_005 - 3_600);
        assert_eq!(a.floor(u32::MAX, 4_000), 2_000_000 + 5 + 600 - 3_600);
    }
}
