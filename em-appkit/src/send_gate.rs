//! How often an app may ask the user to send a message.
//!
//! After a prompt that ended without "Send" (cancelled, or left alone until it closed) the app has
//! to wait for [`WAIT_MS`]. After [`REFUSALS_MAX`] of those in a row it may not ask again until it is
//! opened anew. "Send" starts the count over, also when the radio then refuses the message. There is
//! no limit on messages the user confirms.

/// How long an app waits after a prompt without "Send", milliseconds.
pub const WAIT_MS: u32 = 5000;
/// So many prompts in a row without "Send" end the asking.
pub const REFUSALS_MAX: u8 = 3;

/// Why an app may not ask now.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum GateErr {
    /// Too soon after a prompt without "Send".
    Wait,
    /// Not any more in this run.
    Off,
}

/// The count for one run of an app.
#[derive(Debug, Default)]
pub struct SendGate {
    /// Prompts in a row without "Send", up to [`REFUSALS_MAX`].
    refusals: u8,
    /// When the last of them ended.
    ended_ms: u32,
}

impl SendGate {
    /// Open: the app has not asked yet.
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether the app may ask now. `now_ms` may wrap around.
    ///
    /// # Errors
    ///
    /// See [`GateErr`].
    pub fn ask(&self, now_ms: u32) -> Result<(), GateErr> {
        if self.refusals >= REFUSALS_MAX {
            Err(GateErr::Off)
        } else if self.refusals > 0 && now_ms.wrapping_sub(self.ended_ms) < WAIT_MS {
            Err(GateErr::Wait)
        } else {
            Ok(())
        }
    }

    /// A prompt has ended; `sent`: the user pressed "Send", whatever became of the message.
    pub fn ended(&mut self, sent: bool, now_ms: u32) {
        if self.refusals >= REFUSALS_MAX {
            // Off for the rest of the run, whatever ends now.
        } else if sent {
            self.refusals = 0;
        } else {
            self.refusals += 1;
            self.ended_ms = now_ms;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_app_waits_after_a_refusal() {
        for start in [0, 1000, u32::MAX - 100] {
            let mut g = SendGate::new();
            assert_eq!(g.ask(start), Ok(()));
            g.ended(false, start);
            let at = |ms: u32| start.wrapping_add(ms);
            assert_eq!(g.ask(at(0)), Err(GateErr::Wait));
            assert_eq!(g.ask(at(WAIT_MS - 1)), Err(GateErr::Wait));
            assert_eq!(g.ask(at(WAIT_MS)), Ok(()));
        }
    }

    #[test]
    fn three_refusals_in_a_row_end_the_asking() {
        let mut g = SendGate::new();
        for i in 0..3 {
            assert_eq!(g.ask(i * 10_000), Ok(()));
            g.ended(false, i * 10_000);
        }
        assert_eq!(g.ask(1_000_000), Err(GateErr::Off));
        g.ended(true, 1_000_000);
        assert_eq!(g.ask(2_000_000), Err(GateErr::Off), "off stays off");
    }

    #[test]
    fn send_starts_the_count_over_and_needs_no_wait() {
        let mut g = SendGate::new();
        for i in 0..20 {
            let now = i * 20_000;
            g.ended(false, now);
            g.ended(false, now + 6000);
            assert_eq!(g.ask(now + 12_000), Ok(()));
            g.ended(true, now + 12_000);
            assert_eq!(g.ask(now + 12_000), Ok(()));
        }
    }
}
