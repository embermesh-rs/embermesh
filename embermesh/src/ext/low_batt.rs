//! The low-battery mode of the server roles: when a repeater, room server or sensor enters and
//! leaves eco, and when it hibernates (ZephCore `helpers/LowBattPolicy.h`).
//!
//! *Eco* switches off what the node can do without; its radio still listens. *Hibernate* is a
//! restart after which the node waits, before its radio starts, until the battery has recovered.
//! Pure decisions: the role takes the readings and acts, and the platform does the waiting.
//!
//! All voltages are per cell. A reading below [`NO_CELL_MV`] is no reading, and never a reason to
//! hibernate: a node that cannot measure its battery has to run.

/// The build has eco and the low-battery commands (feature `eco`): the server images.
pub const ECO: bool = cfg!(any(test, feature = "eco"));
/// The build reads the battery for the mode (feature `low-battery`): the server images of the boards
/// that can. A unit test build has it unless it was asked for `eco` alone.
pub const LOW_BATTERY: bool = cfg!(any(
    feature = "low-battery",
    all(test, not(feature = "eco"))
));

/// Below this no cell is running the node: no battery (a board without one reads 0, or a
/// floating divider), not a low one.
pub const NO_CELL_MV: u16 = 2000;
/// Readings in a row that make a change, so the sag of a transmission cannot.
pub const CONFIRM: u8 = 3;
/// Time between two readings. A second more than the platforms take to sample the battery (30 s),
/// so no sample is counted twice.
pub const CHECK_MS: u32 = 31_000;
/// How long a hibernating node waits between two readings.
pub const HIBERNATE_CHECK_SECS: u32 = 600;
/// The lowest limit that can be set.
pub const LIMIT_MIN_MV: u16 = 2100;
/// The highest limit that can be set.
pub const LIMIT_MAX_MV: u16 = 4200;

/// The three limits, in mV per cell.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// Below this the node enters eco.
    pub eco: u16,
    /// Below this it hibernates.
    pub sleep: u16,
    /// From this on it is back to normal.
    pub resume: u16,
}

impl Limits {
    /// The limits for a Li-ion cell.
    pub const DEFAULT: Self = Self {
        eco: 3300,
        sleep: 3200,
        resume: 3600,
    };

    /// Whether the limits lie in the allowed range and in order: sleep, eco, resume
    /// (`lowbattLimitsValid`).
    pub const fn valid(&self) -> bool {
        self.sleep >= LIMIT_MIN_MV
            && self.sleep < self.eco
            && self.eco < self.resume
            && self.resume <= LIMIT_MAX_MV
    }
}

impl Default for Limits {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// What one reading asks for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Verdict {
    /// The battery is below the sleep limit.
    pub hibernate: bool,
    /// Eco by hand has ended: the battery recovered.
    pub clear_manual: bool,
}

/// The policy's state. All zero is its start state, so it can live in `.bss`.
#[derive(Clone, Copy, Debug, Default)]
pub struct LowBatt {
    checked: bool,
    last_check_ms: u32,
    auto_eco: bool,
    /// The battery was below the resume limit since eco was set by hand.
    manual_armed: bool,
    below_eco: u8,
    below_sleep: u8,
    below_resume: u8,
    recovered: u8,
}

/// Counts the hits in a row, up to [`CONFIRM`].
const fn count(n: u8, hit: bool) -> u8 {
    if !hit {
        0
    } else if n < CONFIRM {
        n + 1
    } else {
        n
    }
}

impl LowBatt {
    /// The start state.
    pub const fn new() -> Self {
        Self {
            checked: false,
            last_check_ms: 0,
            auto_eco: false,
            manual_armed: false,
            below_eco: 0,
            below_sleep: 0,
            below_resume: 0,
            recovered: 0,
        }
    }

    /// Whether to take a reading now: the first call, then every [`CHECK_MS`]. Counts the time
    /// since the last reading, so a mode that was off for weeks is due at once.
    pub fn due(&mut self, now_ms: u32) -> bool {
        if self.checked && now_ms.wrapping_sub(self.last_check_ms) < CHECK_MS {
            return false;
        }
        self.checked = true;
        self.last_check_ms = now_ms;
        true
    }

    /// Takes one reading. `auto_on`: the mode is on and there is no external power. `manual_on`:
    /// eco was set by hand; it ends when the battery reaches the resume limit after having been
    /// below it.
    pub fn update(
        &mut self,
        cell_mv: u16,
        lim: &Limits,
        auto_on: bool,
        manual_on: bool,
    ) -> Verdict {
        let mut v = Verdict::default();
        if !auto_on {
            self.auto_off();
        }
        if !manual_on {
            self.manual_armed = false;
        }
        if cell_mv < NO_CELL_MV {
            self.below_eco = 0;
            self.below_sleep = 0;
            self.below_resume = 0;
            self.recovered = 0;
            return v;
        }
        self.below_resume = count(self.below_resume, cell_mv < lim.resume);
        self.recovered = count(self.recovered, cell_mv >= lim.resume);
        if manual_on {
            if self.below_resume >= CONFIRM {
                self.manual_armed = true;
            }
            if self.manual_armed && self.recovered >= CONFIRM {
                self.manual_armed = false;
                v.clear_manual = true;
            }
        }
        if auto_on {
            self.below_eco = count(self.below_eco, cell_mv < lim.eco);
            self.below_sleep = count(self.below_sleep, cell_mv < lim.sleep);
            if self.below_eco >= CONFIRM {
                self.auto_eco = true;
            } else if self.recovered >= CONFIRM {
                self.auto_eco = false;
            }
            v.hibernate = self.below_sleep >= CONFIRM;
        }
        v
    }

    /// The mode is off, or the node has external power: ends automatic eco at once and starts
    /// the counts over.
    pub fn auto_off(&mut self) {
        self.auto_eco = false;
        self.below_eco = 0;
        self.below_sleep = 0;
    }

    /// The low battery holds the node in eco.
    pub const fn auto_eco(&self) -> bool {
        self.auto_eco
    }
}

/// The check at boot, one reading before the radio starts: whether to stay down. A node that was
/// hibernating waits for the resume limit; any other stays down only below the sleep limit.
pub const fn hibernate_at_boot(cell_mv: u16, lim: &Limits, was_hibernating: bool) -> bool {
    let limit = if was_hibernating {
        lim.resume
    } else {
        lim.sleep
    };
    cell_mv >= NO_CELL_MV && cell_mv < limit
}

/// Whether the node was hibernating, or went down to: `shutdown_code` is the shutdown marker of the
/// flash, `retained` the mark in the RAM that a restart keeps. Either is enough, so that a node
/// whose flash cannot be written does not start again at the lower limit, sag and restart, over and
/// over.
pub const fn was_hibernating(shutdown_code: u8, retained: bool) -> bool {
    retained || shutdown_code == crate::datastore::SHUTDOWN_LOW_VOLTAGE
}

/// The voltage of one cell of a pack of `cells` in series.
pub const fn per_cell(pack_mv: u16, cells: u8) -> u16 {
    if cells <= 1 {
        pack_mv
    } else {
        pack_mv / cells as u16
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIM: Limits = Limits::DEFAULT;

    fn feed(p: &mut LowBatt, mv: u16, n: u32, auto_on: bool, manual: bool) -> Verdict {
        let mut v = Verdict::default();
        for _ in 0..n {
            v = p.update(mv, &LIM, auto_on, manual);
        }
        v
    }

    #[test]
    fn unit_lowb_001_eco_needs_three_readings_each_way() {
        let mut p = LowBatt::new();
        feed(&mut p, 3299, 2, true, false);
        assert!(!p.auto_eco());
        // At the limit is not below it: starts over.
        feed(&mut p, 3300, 1, true, false);
        feed(&mut p, 3299, 2, true, false);
        assert!(!p.auto_eco());
        assert!(!feed(&mut p, 3299, 1, true, false).hibernate);
        assert!(p.auto_eco());
        feed(&mut p, 3599, 10, true, false);
        assert!(p.auto_eco());
        feed(&mut p, 3600, 2, true, false);
        assert!(p.auto_eco());
        feed(&mut p, 3600, 1, true, false);
        assert!(!p.auto_eco());
    }

    #[test]
    fn unit_lowb_002_hibernate_needs_three_readings() {
        let mut p = LowBatt::new();
        assert!(!feed(&mut p, 3199, 2, true, false).hibernate);
        assert!(!feed(&mut p, 3200, 1, true, false).hibernate);
        assert!(!feed(&mut p, 3199, 2, true, false).hibernate);
        assert!(feed(&mut p, 3199, 1, true, false).hibernate);
    }

    #[test]
    fn unit_lowb_003_no_reading_never_triggers_and_never_ends_eco() {
        let mut p = LowBatt::new();
        assert!(!feed(&mut p, 0, 10, true, false).hibernate);
        assert!(!feed(&mut p, 1999, 10, true, false).hibernate);
        assert!(!p.auto_eco());
        feed(&mut p, 3250, 3, true, false);
        assert!(p.auto_eco());
        feed(&mut p, 0, 10, true, false);
        assert!(p.auto_eco());
        for was in [false, true] {
            assert!(!hibernate_at_boot(0, &LIM, was));
            assert!(!hibernate_at_boot(1999, &LIM, was));
            assert!(hibernate_at_boot(2000, &LIM, was));
        }
    }

    #[test]
    fn unit_lowb_004_off_or_external_power_ends_automatic_eco_at_once() {
        let mut p = LowBatt::new();
        assert!(!feed(&mut p, 3000, 10, false, false).hibernate);
        assert!(!p.auto_eco());
        feed(&mut p, 3250, 3, true, false);
        assert!(p.auto_eco());
        feed(&mut p, 3250, 1, false, false);
        assert!(!p.auto_eco());
        // The counts start over.
        assert!(!feed(&mut p, 3100, 2, true, false).hibernate);
        assert!(feed(&mut p, 3100, 1, true, false).hibernate);
    }

    #[test]
    fn unit_lowb_005_manual_eco_ends_at_the_resume_limit() {
        let mut p = LowBatt::new();
        assert!(!feed(&mut p, 3500, 3, false, true).clear_manual);
        assert!(!feed(&mut p, 3600, 2, false, true).clear_manual);
        assert!(feed(&mut p, 3600, 1, false, true).clear_manual);
        assert!(!p.auto_eco());
        let mut q = LowBatt::new();
        feed(&mut q, 3250, 3, true, true);
        assert!(q.auto_eco());
        assert!(feed(&mut q, 3650, 3, true, true).clear_manual);
        assert!(!q.auto_eco());
    }

    #[test]
    fn unit_lowb_006_manual_eco_on_a_charged_battery_holds() {
        let mut p = LowBatt::new();
        assert!(!feed(&mut p, 4100, 20, false, true).clear_manual);
        // One sagging reading does not count.
        feed(&mut p, 3590, 1, false, true);
        assert!(!feed(&mut p, 4100, 3, false, true).clear_manual);
        feed(&mut p, 3590, 3, false, true);
        assert!(feed(&mut p, 3600, 3, false, true).clear_manual);
        // Switched off and on again: starts over.
        feed(&mut p, 3500, 3, false, true);
        feed(&mut p, 3700, 1, false, false);
        assert!(!feed(&mut p, 3700, 5, false, true).clear_manual);
    }

    #[test]
    fn unit_lowb_007_boot_limits() {
        assert!(hibernate_at_boot(3199, &LIM, false));
        assert!(!hibernate_at_boot(3200, &LIM, false));
        assert!(hibernate_at_boot(3599, &LIM, true));
        assert!(!hibernate_at_boot(3600, &LIM, true));
    }

    #[test]
    fn due_at_once_then_every_31_seconds_across_the_wrap() {
        let mut p = LowBatt::new();
        assert!(p.due(5));
        assert!(!p.due(5));
        assert!(!p.due(5 + CHECK_MS - 1));
        assert!(p.due(5 + CHECK_MS));
        // Across the wrap of the millisecond clock.
        let mut p = LowBatt::new();
        let t = u32::MAX - 10_000;
        assert!(p.due(t));
        assert!(!p.due(t.wrapping_add(CHECK_MS - 1)));
        assert!(p.due(t.wrapping_add(CHECK_MS)));
        // Switched on again after more than half the clock's range: due at once.
        let mut p = LowBatt::new();
        assert!(p.due(0));
        assert!(p.due(3_000_000_000));
    }

    #[test]
    fn limits_range_and_order() {
        let l = |eco, sleep, resume| Limits { eco, sleep, resume }.valid();
        assert!(Limits::DEFAULT.valid());
        assert!(l(2101, 2100, 2102));
        assert!(!l(2101, 2099, 2102));
        assert!(l(4199, 4198, 4200));
        assert!(!l(4199, 4198, 4201));
        assert!(!l(3300, 3300, 3600), "sleep = eco");
        assert!(!l(3600, 3200, 3600), "eco = resume");
        assert!(!l(0, 0, 0));
    }

    #[test]
    fn a_pack_is_judged_by_the_cell() {
        assert_eq!(per_cell(3700, 1), 3700);
        assert_eq!(per_cell(3700, 0), 3700);
        assert_eq!(per_cell(7401, 2), 3700);
        assert_eq!(per_cell(0, 2), 0);
    }
}
