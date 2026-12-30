//! The low-battery mode in a server role (ZephCore `app/LowBattery.cpp`): takes the readings,
//! applies eco and asks for the hibernation. The decisions are [`crate::ext::low_batt`]'s.
//!
//! Eco lies over the settings and never changes them: the GPS and the LEDs go off, and a repeater
//! stops repeating ([`LowBattery::eco_active`]). The radio still listens, so a remote admin can
//! log in.
//!
//! In a build without the feature `low-battery` (a board that cannot read its battery) only eco by
//! hand is left, and without `eco` nothing.

use crate::board::Board;
use crate::ext::low_batt::{ECO, LOW_BATTERY, LowBatt, per_cell};
use crate::prefs::NodePrefs;

/// What the role has to do after [`LowBattery::step`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct LowBattStep {
    /// Eco by hand ended: the prefs changed.
    pub(crate) save_prefs: bool,
    /// Restart and wait for the battery.
    pub(crate) hibernate: bool,
}

/// The state of the mode in one role; all zero at the start.
#[derive(Debug, Default)]
pub(crate) struct LowBattery {
    policy: LowBatt,
    /// Eco is in force on the board.
    eco_applied: bool,
}

impl LowBattery {
    /// The start state.
    pub(crate) const fn new() -> Self {
        Self {
            policy: LowBatt::new(),
            eco_applied: false,
        }
    }

    /// At the end of every step of the role. Reads the battery only while the mode or eco by hand
    /// is on, and asks for no wake-up of its own: the mesh loop runs often enough.
    ///
    /// External power that the board cannot tell counts as none: the node is then judged by its
    /// battery, which a charger lifts.
    #[inline(never)]
    pub(crate) fn step(
        &mut self,
        now_ms: u32,
        cells: u8,
        prefs: &mut NodePrefs,
        board: &mut dyn Board,
    ) -> LowBattStep {
        let out = if LOW_BATTERY {
            self.check(now_ms, cells, prefs, board)
        } else {
            LowBattStep::default()
        };
        if ECO {
            self.apply(prefs, board);
        }
        out
    }

    /// Takes a reading when one is due, and decides by it.
    fn check(
        &mut self,
        now_ms: u32,
        cells: u8,
        prefs: &mut NodePrefs,
        board: &mut dyn Board,
    ) -> LowBattStep {
        let mut out = LowBattStep::default();
        if prefs.lowbatt_on == 0 {
            self.policy.auto_off();
        }
        if (prefs.lowbatt_on != 0 || prefs.eco_on != 0) && self.policy.due(now_ms) {
            let auto_on = prefs.lowbatt_on != 0
                && board.external_powered() != Some(true)
                && !board.usb_host_present();
            let cell_mv = per_cell(board.battery_mv().unwrap_or(0), cells);
            let v =
                self.policy
                    .update(cell_mv, &prefs.lowbatt_limits(), auto_on, prefs.eco_on != 0);
            // Not in the middle of an update: a later check asks again.
            out.hibernate = v.hibernate && !board.update_running();
            // Eco by hand does not outlast a hibernation: the node comes back charged.
            if v.clear_manual || (out.hibernate && prefs.eco_on != 0) {
                prefs.eco_on = 0;
                out.save_prefs = true;
            }
        }
        out
    }

    /// Puts eco into force on the board, or ends it.
    fn apply(&mut self, prefs: &NodePrefs, board: &mut dyn Board) {
        let eco = self.eco_active(prefs);
        if eco != self.eco_applied {
            self.eco_applied = eco;
            board.set_leds_off(eco || prefs.leds_disabled != 0);
            if let Some(gps) = board.gps() {
                gps.set_enabled(!eco && prefs.gps_enabled != 0);
            }
        } else if eco
            && let Some(gps) = board.gps()
            && gps.enabled()
        {
            // A command or the device's own switch turned it on: the setting is saved and acts when
            // eco ends.
            gps.set_enabled(false);
        }
    }

    /// The node is in eco, by hand or because of a low battery.
    pub(crate) fn eco_active(&self, prefs: &NodePrefs) -> bool {
        self.auto_eco() || (ECO && prefs.eco_on != 0)
    }

    /// The low battery holds the node in eco.
    pub(crate) fn auto_eco(&self) -> bool {
        LOW_BATTERY && self.policy.auto_eco()
    }
}

#[cfg(all(test, all(feature = "eco", not(feature = "low-battery"))))]
mod eco_tests {
    use super::*;
    use crate::ext::low_batt::CHECK_MS;
    use crate::prefs::BuildDefaults;
    use crate::testkit::FakeBoard;

    /// Without a battery reading only eco by hand acts, also when the prefs come from a node that
    /// had the mode on.
    #[test]
    fn only_eco_by_hand_acts_and_no_battery_is_read() {
        let mut lb = LowBattery::new();
        let mut prefs = NodePrefs::repeater(&BuildDefaults::default());
        let mut board = FakeBoard {
            battery_mv: Some(3100),
            ..FakeBoard::default()
        };
        prefs.lowbatt_on = 1;
        for (eco, leds_off) in [(0, None), (1, Some(true)), (0, Some(false))] {
            prefs.eco_on = eco;
            for i in 0..5 {
                let r = lb.step(i * CHECK_MS, 1, &mut prefs, &mut board);
                assert_eq!(r, LowBattStep::default());
            }
            assert_eq!(board.leds_off, leds_off);
            assert_eq!(lb.eco_active(&prefs), eco != 0);
            assert!(!lb.auto_eco());
        }
        assert_eq!(board.battery_reads, 0);
    }
}

#[cfg(all(test, any(feature = "low-battery", not(feature = "eco"))))]
mod tests {
    use super::*;
    use crate::ext::low_batt::CHECK_MS;
    use crate::prefs::BuildDefaults;
    use crate::testkit::{FakeBoard, FakeGps};

    struct Node {
        lb: LowBattery,
        prefs: NodePrefs,
        board: FakeBoard,
        now: u32,
        cells: u8,
    }

    impl Node {
        fn new() -> Self {
            let mut prefs = NodePrefs::repeater(&BuildDefaults::default());
            prefs.lowbatt_on = 1;
            prefs.gps_enabled = 1;
            let gps = FakeGps::default();
            crate::gps::GpsLink::set_enabled(&gps, true);
            Self {
                lb: LowBattery::new(),
                prefs,
                board: FakeBoard {
                    gps: Some(gps),
                    ..FakeBoard::default()
                },
                now: 0,
                cells: 1,
            }
        }

        /// `n` readings of `mv`, one per check; the last result.
        fn feed(&mut self, mv: u16, n: u32) -> LowBattStep {
            self.board.battery_mv = Some(mv);
            let mut r = LowBattStep::default();
            for _ in 0..n {
                r = self
                    .lb
                    .step(self.now, self.cells, &mut self.prefs, &mut self.board);
                self.now = self.now.wrapping_add(CHECK_MS);
            }
            r
        }

        fn gps_on(&self) -> bool {
            crate::gps::GpsLink::enabled(self.board.gps.as_ref().unwrap())
        }
    }

    #[test]
    fn nothing_is_read_while_the_mode_is_off() {
        let mut n = Node::new();
        n.prefs.lowbatt_on = 0;
        assert_eq!(n.feed(2500, 10), LowBattStep::default());
        assert_eq!(n.board.battery_reads, 0);
        assert_eq!(n.board.leds_off, None);
    }

    #[test]
    fn the_battery_is_read_once_per_check_however_often_the_loop_runs() {
        let mut n = Node::new();
        n.board.battery_mv = Some(3100);
        for ms in 0..CHECK_MS {
            if ms % 500 == 0 {
                let r = n.lb.step(ms, 1, &mut n.prefs, &mut n.board);
                assert!(!r.hibernate);
            }
        }
        assert_eq!(n.board.battery_reads, 1);
    }

    #[test]
    fn eco_lies_over_the_settings() {
        let mut n = Node::new();
        let before = n.prefs.clone();
        assert_eq!(n.feed(3250, 3), LowBattStep::default());
        assert!(n.lb.eco_active(&n.prefs) && n.lb.auto_eco());
        assert_eq!(n.board.leds_off, Some(true));
        assert!(!n.gps_on());
        assert_eq!(n.prefs, before, "eco changes no setting");
        n.feed(3700, 3);
        assert!(!n.lb.eco_active(&n.prefs));
        assert_eq!(n.board.leds_off, Some(false));
        assert!(n.gps_on());
        // LEDs and a GPS that the owner switched off stay off.
        n.prefs.leds_disabled = 1;
        n.prefs.gps_enabled = 0;
        n.feed(3250, 3);
        n.feed(3700, 3);
        assert_eq!(n.board.leds_off, Some(true));
        assert!(!n.gps_on());
    }

    #[test]
    fn eco_by_hand_acts_at_once_and_ends_saved() {
        let mut n = Node::new();
        n.prefs.lowbatt_on = 0;
        n.prefs.eco_on = 1;
        n.feed(3500, 1);
        assert_eq!(n.board.leds_off, Some(true));
        assert!(!n.lb.auto_eco());
        n.feed(3500, 2);
        let r = n.feed(3600, 3);
        assert!(r.save_prefs && !r.hibernate);
        assert_eq!(n.prefs.eco_on, 0);
        assert_eq!(n.board.leds_off, Some(false));
    }

    #[test]
    fn an_update_holds_the_hibernation_off() {
        let mut n = Node::new();
        n.prefs.eco_on = 1;
        n.board.updating = true;
        for _ in 0..10 {
            assert_eq!(n.feed(3100, 1), LowBattStep::default());
        }
        assert_eq!(n.prefs.eco_on, 1);
        // At the next check after it.
        n.board.updating = false;
        assert!(n.feed(3100, 1).hibernate);
    }

    #[test]
    fn a_failed_reading_starts_the_count_over() {
        let mut n = Node::new();
        assert!(!n.feed(3100, 2).hibernate);
        n.board.battery_mv = None;
        n.lb.step(n.now, 1, &mut n.prefs, &mut n.board);
        n.now += CHECK_MS;
        assert!(!n.feed(3100, 2).hibernate);
        assert!(n.feed(3100, 1).hibernate);
    }

    #[test]
    fn hibernate_clears_eco_by_hand() {
        let mut n = Node::new();
        let r = n.feed(3100, 3);
        assert!(r.hibernate && !r.save_prefs);
        let mut n = Node::new();
        n.prefs.eco_on = 1;
        let r = n.feed(3100, 3);
        assert!(r.hibernate && r.save_prefs);
        assert_eq!(n.prefs.eco_on, 0);
    }

    #[test]
    fn external_power_or_a_usb_host_stops_it_but_unknown_does_not() {
        for (ext, host, hibernates) in [
            (Some(true), false, false),
            (Some(false), true, false),
            (None, true, false),
            (Some(false), false, true),
            (None, false, true),
        ] {
            let mut n = Node::new();
            n.board.external_powered = ext;
            n.board.usb_host = host;
            assert_eq!(n.feed(3100, 5).hibernate, hibernates, "{ext:?} {host}");
            assert_eq!(n.lb.auto_eco(), hibernates);
        }
    }

    #[test]
    fn no_battery_reading_never_hibernates() {
        let mut n = Node::new();
        n.feed(3250, 3);
        n.board.battery_mv = None;
        for _ in 0..10 {
            let r = n.lb.step(n.now, 1, &mut n.prefs, &mut n.board);
            n.now += CHECK_MS;
            assert!(!r.hibernate);
        }
    }

    #[test]
    fn two_cells_in_series_are_judged_by_the_cell() {
        let mut n = Node::new();
        n.cells = 2;
        assert!(!n.feed(6400, 5).hibernate);
        assert!(n.lb.auto_eco());
        assert!(n.feed(6398, 3).hibernate);
    }
}
