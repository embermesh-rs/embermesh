//! The front light's state machine.
//!
//! On a TFT the light is the screen: anything that wakes the UI (boot, a button, a message)
//! lights it, and it goes dark a timeout after the last activity. A bistable (e-paper) board
//! keeps its picture, so its light is manual: only the touch pad (the "light key") turns it on, an
//! incoming message lights it only if the user enabled "light on message", and boot never does.
//! On both the user can stop messages from lighting it (`screen.wake`, "Msg wake"), which
//! overrides "light on message". In both modes the light, once on, stays on for the timeout after
//! any activity; a message counts as activity unless the user stopped it.
//!
//! Times are milliseconds on a wrapping `u32` clock.

/// What happened that may want the light.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cause {
    /// A button other than the light key (a press or a finished gesture).
    Button,
    /// The light key: the touch pad on the T-Echo.
    Key,
    /// An incoming message.
    Message {
        /// The user's `wake_on_msg`. Off: the message neither lights the light nor keeps it on.
        wake: bool,
    },
}

/// The light: on or off, and when it goes off.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Light {
    manual: bool,
    msg_light: bool,
    off_at: Option<u32>,
}

impl Light {
    /// The light at boot. A manual light starts off. Otherwise it is on for `hold_ms` (the
    /// splash and the timeout) from `now`.
    pub const fn boot(manual: bool, msg_light: bool, now: u32, hold_ms: u32) -> Self {
        Self {
            manual,
            msg_light,
            off_at: if manual {
                None
            } else {
                Some(now.wrapping_add(hold_ms))
            },
        }
    }

    /// The light is on.
    pub const fn lit(&self) -> bool {
        self.off_at.is_some()
    }

    /// The light is manual (bistable panel).
    pub const fn manual(&self) -> bool {
        self.manual
    }

    /// "Light on message" is enabled.
    pub const fn msg_light(&self) -> bool {
        self.msg_light
    }

    /// Whether `cause` turns an unlit light on.
    pub const fn lights(&self, cause: Cause) -> bool {
        match cause {
            Cause::Key => true,
            Cause::Button => !self.manual,
            Cause::Message { wake } => wake && (!self.manual || self.msg_light),
        }
    }

    /// Applies `cause` at `now`, with the light staying on for `timeout_ms` after it. A lit light
    /// is kept on by any cause but a message with `wake` off. True if the light was off and has just been turned on (the caller
    /// switches the hardware).
    pub fn event(&mut self, cause: Cause, now: u32, timeout_ms: u32) -> bool {
        if matches!(cause, Cause::Message { wake: false }) {
            return false;
        }
        if self.lit() {
            self.off_at = Some(now.wrapping_add(timeout_ms));
            false
        } else if self.lights(cause) {
            self.off_at = Some(now.wrapping_add(timeout_ms));
            true
        } else {
            false
        }
    }

    /// Turns the light on regardless of the mode (a notice that must be seen).
    pub fn force_on(&mut self, now: u32, timeout_ms: u32) {
        self.off_at = Some(now.wrapping_add(timeout_ms));
    }

    /// Time passed to `now`. True if the light has just gone off.
    pub fn tick(&mut self, now: u32) -> bool {
        match self.off_at {
            Some(t) if now.wrapping_sub(t) as i32 >= 0 => {
                self.off_at = None;
                true
            }
            _ => false,
        }
    }

    /// Flips "light on message"; the new value.
    pub fn toggle_msg_light(&mut self) -> bool {
        self.msg_light = !self.msg_light;
        self.msg_light
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const T: u32 = 10_000;
    const MSG: Cause = Cause::Message { wake: true };
    const QUIET_MSG: Cause = Cause::Message { wake: false };

    #[test]
    fn a_tft_light_follows_every_wake() {
        let mut l = Light::boot(false, false, 0, 13_000);
        assert!(l.lit(), "boot lights a TFT");
        assert!(!l.tick(12_999));
        assert!(l.tick(13_000));
        assert!(!l.lit());
        for cause in [Cause::Button, Cause::Key, MSG] {
            let mut l = Light::boot(false, false, 0, 0);
            l.tick(0);
            assert!(l.event(cause, 20_000, T), "{cause:?}");
            assert!(l.lit());
        }
    }

    #[test]
    fn with_wake_off_a_message_does_not_light_a_dark_tft() {
        let mut l = Light::boot(false, false, 0, 0);
        l.tick(0);
        assert!(!l.event(QUIET_MSG, 1_000, T));
        assert!(!l.lit());
        assert!(l.event(Cause::Button, 2_000, T), "a button still lights it");
    }

    #[test]
    fn with_wake_off_a_message_leaves_a_lit_tft_to_its_timeout() {
        let mut l = Light::boot(false, false, 0, T);
        assert!(!l.event(QUIET_MSG, 5_000, T), "already lit");
        assert!(l.lit(), "not switched off either");
        assert!(l.tick(T), "not extended");
    }

    #[test]
    fn with_wake_off_a_message_never_lights_a_manual_light() {
        for msg_light in [false, true] {
            let mut l = Light::boot(true, msg_light, 0, 0);
            assert!(!l.event(QUIET_MSG, 1_000, T), "{msg_light}");
            assert!(!l.lit());
        }
    }

    #[test]
    fn with_wake_off_a_message_leaves_a_lit_manual_light_to_its_timeout() {
        let mut l = Light::boot(true, false, 0, 0);
        assert!(l.event(Cause::Key, 0, T));
        assert!(!l.event(QUIET_MSG, 5_000, T), "already lit");
        assert!(l.lit(), "not switched off either");
        assert!(l.tick(T), "not extended");
    }

    #[test]
    fn a_manual_light_starts_off() {
        let mut l = Light::boot(true, false, 0, 13_000);
        assert!(!l.lit());
        assert!(!l.tick(100_000), "nothing to switch off");
    }

    #[test]
    fn a_manual_light_only_comes_on_from_the_key() {
        let mut l = Light::boot(true, false, 0, 0);
        assert!(!l.event(Cause::Button, 1_000, T));
        assert!(!l.event(MSG, 2_000, T));
        assert!(!l.lit());
        assert!(l.event(Cause::Key, 3_000, T));
        assert!(l.lit());
    }

    #[test]
    fn a_message_lights_a_manual_light_only_when_enabled() {
        let mut l = Light::boot(true, false, 0, 0);
        assert!(!l.event(MSG, 0, T));
        assert!(l.toggle_msg_light());
        assert!(l.event(MSG, 1, T));
        assert!(l.lit());
        l.tick(1 + T);
        assert!(!l.toggle_msg_light());
        assert!(!l.event(MSG, 20_000, T));
        assert!(!l.lit());
    }

    #[test]
    fn it_goes_off_after_the_timeout_and_activity_extends_it() {
        let mut l = Light::boot(true, false, 0, 0);
        assert!(l.event(Cause::Key, 1_000, T));
        assert!(!l.tick(1_000 + T - 1));
        // Any cause keeps a lit light on, even one that would not light it.
        assert!(!l.event(Cause::Button, 5_000, T));
        assert!(!l.tick(1_000 + T), "extended to 15 s");
        assert!(l.tick(5_000 + T));
        assert!(!l.lit());
        assert!(!l.tick(5_000 + T + 1), "off only once");
    }

    #[test]
    fn the_option_never_lights_the_boot() {
        let l = Light::boot(true, true, 0, 13_000);
        assert!(!l.lit(), "the option never lights the boot");
        assert!(l.msg_light());
        assert!(l.manual());
    }

    #[test]
    fn force_on_lights_a_manual_light() {
        let mut l = Light::boot(true, false, 0, 0);
        l.force_on(500, T);
        assert!(l.lit());
        assert!(l.tick(500 + T));
    }

    #[test]
    fn the_clock_wrap_is_handled() {
        let mut l = Light::boot(true, false, 0, 0);
        assert!(l.event(Cause::Key, u32::MAX - 1_000, T));
        assert!(!l.tick(u32::MAX));
        assert!(!l.tick(T - 1_002));
        assert!(l.tick(T - 1_001));
    }
}
