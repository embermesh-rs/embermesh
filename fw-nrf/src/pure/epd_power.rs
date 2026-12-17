//! Whether the e-paper controller is awake, asleep or must be set up, and what the next refresh
//! has to do about it.
//!
//! While the screen is off the SSD1681 is put in deep sleep (command 0x10, mode 1): the panel
//! keeps its picture with no power, and the controller stops drawing its idle current. Only a
//! hardware reset wakes it, and the reset clears its registers. Whether the RAM that holds the
//! previous picture (the base of a partial refresh) survives is not something the firmware relies
//! on (the datasheet says mode 1 keeps it, but it is not tested here), so the first refresh after
//! a wake is a full one: it ignores the old picture and rewrites both RAM planes, which makes the
//! base image right again. The same goes for the first refresh after boot and after a bus error.

/// Where the controller is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum State {
    /// Not set up (never used, or the last transfer failed): its state is unknown.
    #[default]
    Unready,
    /// Set up and idle, its RAM holds the picture on the glass.
    Awake,
    /// In deep sleep.
    Asleep,
}

/// What a refresh has to do first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RefreshPlan {
    /// Reset and set the controller up before the transfer.
    pub reset: bool,
    /// The refresh is a full one (it was asked to be, or the base image cannot be trusted).
    pub full: bool,
}

/// The controller's power state.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EpdPower {
    state: State,
}

impl EpdPower {
    /// A controller that has not been set up.
    pub const fn new() -> Self {
        Self {
            state: State::Unready,
        }
    }

    /// What a refresh (`want_full`: the caller asks for a full one) must do now.
    pub const fn plan(&self, want_full: bool) -> RefreshPlan {
        match self.state {
            State::Awake => RefreshPlan {
                reset: false,
                full: want_full,
            },
            State::Unready | State::Asleep => RefreshPlan {
                reset: true,
                full: true,
            },
        }
    }

    /// A refresh finished: the controller is awake and its RAM holds what is on the glass.
    pub fn refreshed(&mut self) {
        self.state = State::Awake;
    }

    /// Whether the deep-sleep command should be sent now (only an awake controller needs it).
    pub const fn sleep_due(&self) -> bool {
        matches!(self.state, State::Awake)
    }

    /// The deep-sleep command went out.
    pub fn slept(&mut self) {
        self.state = State::Asleep;
    }

    /// A transfer failed or the panel did not answer: nothing is known about the controller.
    pub fn failed(&mut self) {
        self.state = State::Unready;
    }

    /// Whether the controller is in deep sleep.
    pub const fn is_asleep(&self) -> bool {
        matches!(self.state, State::Asleep)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_refresh_resets_and_is_full() {
        let p = EpdPower::new();
        assert_eq!(
            p.plan(false),
            RefreshPlan {
                reset: true,
                full: true
            }
        );
        assert!(!p.sleep_due());
    }

    #[test]
    fn awake_keeps_what_was_asked() {
        let mut p = EpdPower::new();
        p.refreshed();
        assert_eq!(
            p.plan(false),
            RefreshPlan {
                reset: false,
                full: false
            }
        );
        assert_eq!(
            p.plan(true),
            RefreshPlan {
                reset: false,
                full: true
            }
        );
    }

    #[test]
    fn sleep_is_sent_once() {
        let mut p = EpdPower::new();
        p.refreshed();
        assert!(p.sleep_due());
        p.slept();
        assert!(p.is_asleep());
        assert!(!p.sleep_due());
    }

    #[test]
    fn wake_from_sleep_resets_and_forces_full() {
        let mut p = EpdPower::new();
        p.refreshed();
        p.slept();
        assert_eq!(
            p.plan(false),
            RefreshPlan {
                reset: true,
                full: true
            }
        );
        p.refreshed();
        assert!(!p.is_asleep());
        assert!(p.sleep_due());
        assert!(!p.plan(false).full);
    }

    #[test]
    fn failure_forgets_everything() {
        for start_asleep in [false, true] {
            let mut p = EpdPower::new();
            p.refreshed();
            if start_asleep {
                p.slept();
            }
            p.failed();
            assert!(!p.sleep_due());
            assert!(!p.is_asleep());
            assert_eq!(
                p.plan(false),
                RefreshPlan {
                    reset: true,
                    full: true
                }
            );
        }
    }
}
