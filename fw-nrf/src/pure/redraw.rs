//! When an e-paper redraws without anybody touching it.
//!
//! A bistable panel is refreshed only for a reason, never on a timer. The clock and the uptime
//! are not reasons: they catch up whenever the screen redraws for another one (a message, a
//! button, a page change, a GPS fix, an alert). The battery is a reason only once its percentage
//! has moved [`BATTERY_STEP`] points from the one on the glass; smaller moves wait for the next
//! redraw.

/// Battery percentage points since the last redraw that justify a redraw by themselves.
pub const BATTERY_STEP: u8 = 10;

/// Whether the battery moved enough from `drawn` (the percentage on the glass) to `now`.
pub const fn battery_moved(drawn: u8, now: u8) -> bool {
    drawn.abs_diff(now) >= BATTERY_STEP
}

/// What the idle loop watches for between redraws.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Watch {
    /// Battery percentage on the glass; `None` before the first redraw or while unmeasured.
    drawn_pct: Option<u8>,
    fix: bool,
    pairing: bool,
}

impl Watch {
    /// Nothing drawn yet.
    pub const fn new() -> Self {
        Self {
            drawn_pct: None,
            fix: false,
            pairing: false,
        }
    }

    /// The panel was redrawn showing `pct` (`None`: no battery reading).
    pub fn drawn(&mut self, pct: Option<u8>) {
        self.drawn_pct = pct;
    }

    /// Looks at the current state: the battery percentage (`None`: unmeasured), whether the GPS
    /// has a fix and whether a BLE pairing PIN is on offer. True if that is a reason to redraw: a
    /// fix just gained, the pairing PIN shown or withdrawn, or a battery move of
    /// [`BATTERY_STEP`] points. The fix and the pairing edges are reported once.
    pub fn observe(&mut self, pct: Option<u8>, fix: bool, pairing: bool) -> bool {
        let fix_gained = fix && !self.fix;
        let pairing_changed = pairing != self.pairing;
        self.fix = fix;
        self.pairing = pairing;
        let battery = matches!((self.drawn_pct, pct), (Some(d), Some(n)) if battery_moved(d, n));
        fix_gained || pairing_changed || battery
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_battery_needs_ten_points() {
        assert!(!battery_moved(80, 80));
        assert!(!battery_moved(80, 71));
        assert!(!battery_moved(80, 89));
        assert!(battery_moved(80, 70));
        assert!(battery_moved(80, 90));
        assert!(battery_moved(100, 0));
        assert!(battery_moved(0, 10));
        assert!(!battery_moved(0, 9));
    }

    #[test]
    fn small_battery_moves_wait_for_another_redraw() {
        let mut w = Watch::new();
        w.drawn(Some(87));
        for pct in [87, 86, 80, 78, 96] {
            assert!(!w.observe(Some(pct), false, false), "{pct}");
        }
        assert!(w.observe(Some(77), false, false));
        assert!(w.observe(Some(97), false, false));
        // The redraw records the new level: the same reading is quiet again.
        w.drawn(Some(77));
        assert!(!w.observe(Some(77), false, false));
        assert!(!w.observe(Some(70), false, false));
        assert!(w.observe(Some(67), false, false));
    }

    #[test]
    fn no_battery_reading_never_triggers() {
        let mut w = Watch::new();
        assert!(
            !w.observe(Some(5), false, false),
            "nothing on the glass yet"
        );
        w.drawn(None);
        assert!(!w.observe(Some(5), false, false));
        w.drawn(Some(50));
        assert!(!w.observe(None, false, false));
    }

    #[test]
    fn a_gained_fix_is_reported_once() {
        let mut w = Watch::new();
        assert!(!w.observe(None, false, false));
        assert!(w.observe(None, true, false));
        assert!(!w.observe(None, true, false), "still the same fix");
        assert!(!w.observe(None, false, false), "losing it is not a reason");
        assert!(w.observe(None, true, false), "a new fix is");
    }

    #[test]
    fn the_pairing_pin_showing_and_leaving_both_redraw() {
        let mut w = Watch::new();
        assert!(w.observe(None, false, true));
        assert!(!w.observe(None, false, true));
        assert!(w.observe(None, false, false));
        assert!(!w.observe(None, false, false));
    }

    #[test]
    fn several_reasons_at_once_are_one_redraw() {
        let mut w = Watch::new();
        w.drawn(Some(90));
        assert!(w.observe(Some(50), true, true));
        assert!(!w.observe(Some(90), true, true), "edges are consumed");
    }
}
