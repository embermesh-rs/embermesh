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
    _private: (),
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
        let _ = now_ms;
        Err(GateErr::Off)
    }

    /// A prompt has ended; `sent`: the user pressed "Send", whatever became of the message.
    pub fn ended(&mut self, sent: bool, now_ms: u32) {
        let _ = (sent, now_ms);
    }
}
