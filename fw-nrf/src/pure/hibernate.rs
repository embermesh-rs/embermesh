//! When a node that waits for its battery (the low-battery mode of the server roles) starts again.

use embermesh::ext::low_batt::{HIBERNATE_CHECK_SECS, Limits, hibernate_at_boot};

/// Seconds between two looks at the USB power, each of which also reloads the 30 s watchdog.
pub const STEP_SECS: u32 = 20;
/// Steps between two readings of the battery.
const STEPS_PER_READING: u32 = HIBERNATE_CHECK_SECS / STEP_SECS;
/// Readings after which the node restarts whatever they were (6 hours). The wait switches off
/// rails that are on at boot. Should that make a board read its battery low, the reading at the
/// boot, with the rails on, still decides, and the node cannot stay down for good.
const READINGS_MAX: u32 = 36;

/// The boot-marker word of the retained RAM (`chip::retained`) while a node hibernates or goes down
/// to: "no marker" under a magic of its own, so that an image that does not know it reads no
/// marker.
pub const HIBERNATING_WORD: u32 = 0x51EE_FF00;

/// Whether a node stays down at a boot: `pin_reset` is a press of the reset button, which starts it
/// once whatever the battery (`cell_mv`, 0 for no reading).
pub const fn stay_down(cell_mv: u16, lim: &Limits, was_hibernating: bool, pin_reset: bool) -> bool {
    !pin_reset && hibernate_at_boot(cell_mv, lim, was_hibernating)
}

/// What to do at one step of the wait.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// Go on waiting.
    Wait,
    /// Read the battery, and give the reading to [`Wait::over`].
    Read,
    /// Restart: the node has external power.
    Restart,
}

/// The wait: steps and readings so far.
#[derive(Clone, Copy, Debug, Default)]
pub struct Wait {
    steps: u32,
    readings: u32,
}

impl Wait {
    /// A wait that has just begun.
    pub const fn new() -> Self {
        Self {
            steps: 0,
            readings: 0,
        }
    }

    /// Another [`STEP_SECS`] have passed.
    pub fn step(&mut self, external_power: bool) -> Step {
        if external_power {
            return Step::Restart;
        }
        self.steps += 1;
        if self.steps < STEPS_PER_READING {
            return Step::Wait;
        }
        self.steps = 0;
        Step::Read
    }

    /// Whether the wait ends with this reading, in mV per cell (0 for none): the battery has
    /// recovered, or cannot be read, or the node has waited long enough to read it at a boot.
    pub fn over(&mut self, cell_mv: u16, lim: &Limits) -> bool {
        self.readings += 1;
        self.readings >= READINGS_MAX || !hibernate_at_boot(cell_mv, lim, true)
    }
}

#[cfg(all(test, not(target_os = "none")))]
mod tests {
    use super::*;

    const LIM: Limits = Limits::DEFAULT;

    #[test]
    fn the_reset_button_starts_it_once() {
        for was in [false, true] {
            assert!(stay_down(3000, &LIM, was, false));
            assert!(!stay_down(3000, &LIM, was, true));
        }
        // The cell has recovered a little without its load: only the mark keeps the node down.
        assert!(stay_down(3300, &LIM, true, false));
        assert!(!stay_down(3300, &LIM, false, false));
    }

    #[test]
    fn the_retained_word_is_no_boot_marker() {
        // The markers have the magic 0xB007.
        assert_ne!(HIBERNATING_WORD >> 16, 0xB007);
        assert_ne!(HIBERNATING_WORD, 0);
    }

    #[test]
    fn a_reading_every_ten_minutes() {
        let mut w = Wait::new();
        for round in 0..3 {
            for step in 1..30 {
                assert_eq!(w.step(false), Step::Wait, "{round} {step}");
            }
            assert_eq!(w.step(false), Step::Read);
        }
    }

    #[test]
    fn external_power_ends_it_at_the_next_step() {
        let mut w = Wait::new();
        assert_eq!(w.step(false), Step::Wait);
        assert_eq!(w.step(true), Step::Restart);
    }

    #[test]
    fn it_ends_at_the_resume_limit_or_without_a_reading() {
        let over = |mv| Wait::new().over(mv, &LIM);
        assert!(!over(2000) && !over(3200) && !over(3599));
        assert!(over(3600) && over(4200) && over(u16::MAX));
        assert!(over(0) && over(1999));
    }

    #[test]
    fn no_reading_keeps_a_node_down_for_more_than_six_hours() {
        let mut w = Wait::new();
        let mut secs = 0;
        loop {
            secs += STEP_SECS;
            match w.step(false) {
                Step::Wait => {}
                Step::Read if w.over(3000, &LIM) => break,
                Step::Read => {}
                Step::Restart => panic!("no external power"),
            }
        }
        assert_eq!(secs, 6 * 3600);
    }
}
