//! The UI's local silence of a find-me alert after a button press.
//!
//! The role is the only writer of `FIND_UNTIL`. A press sends `EV_FIND_STOP` and also silences
//! the alert here at once (the alarm and the overlay), in case the event is lost. Presses are
//! still used up for a short while, until the role's stop shows (`FIND_UNTIL` changes); if it
//! does not, the buttons work again after [`SWALLOW_MS`] and the device stays quiet.

/// How long presses are still used up after a silence, waiting for the role's stop.
pub const SWALLOW_MS: u32 = 2000;

/// A press silenced the alert for one `FIND_UNTIL` value.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FindSilence {
    /// The `FIND_UNTIL` the press silenced and the clock when it did.
    state: Option<(u32, u32)>,
}

impl FindSilence {
    /// No silence.
    pub const fn new() -> Self {
        Self { state: None }
    }

    /// A press silenced the alert whose end is `until` (0 = none: nothing to silence).
    pub fn silence(&mut self, until: u32, now_ms: u32) {
        self.state = (until != 0).then_some((until, now_ms));
    }

    /// Follows `FIND_UNTIL`: a stop (0) or a new alert ends the silence.
    pub fn sync(&mut self, until: u32) {
        if self.state.is_some_and(|(u, _)| u != until) {
            self.state = None;
        }
    }

    /// The alert is silenced here: no alarm, no overlay.
    pub fn silenced(&self) -> bool {
        self.state.is_some()
    }

    /// Presses are still used up: silenced, the role has not stopped it, and within the window.
    pub fn swallowing(&self, now_ms: u32) -> bool {
        self.state
            .is_some_and(|(_, at)| now_ms.wrapping_sub(at) < SWALLOW_MS)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn starts_unsilenced() {
        let s = FindSilence::new();
        assert!(!s.silenced());
        assert!(!s.swallowing(0));
    }

    #[test]
    fn press_silences_and_swallows_for_the_window() {
        let mut s = FindSilence::new();
        s.silence(5001, 1000);
        s.sync(5001);
        assert!(s.silenced());
        assert!(s.swallowing(1000));
        assert!(s.swallowing(1000 + SWALLOW_MS - 1));
        // The role never stopped it: presses work again, the alert stays silent.
        assert!(!s.swallowing(1000 + SWALLOW_MS));
        assert!(s.silenced());
    }

    #[test]
    fn the_roles_stop_ends_the_silence() {
        let mut s = FindSilence::new();
        s.silence(5001, 1000);
        s.sync(0);
        assert!(!s.silenced());
        assert!(!s.swallowing(1001));
    }

    #[test]
    fn a_new_alert_is_not_silenced() {
        let mut s = FindSilence::new();
        s.silence(5001, 1000);
        s.sync(9001);
        assert!(!s.silenced());
    }

    #[test]
    fn nothing_to_silence_when_until_is_zero() {
        let mut s = FindSilence::new();
        s.silence(0, 1000);
        assert!(!s.silenced());
    }

    #[test]
    fn window_survives_clock_wrap() {
        let mut s = FindSilence::new();
        s.silence(7, u32::MAX - 100);
        assert!(s.swallowing(50));
        assert!(!s.swallowing(SWALLOW_MS));
    }
}
