//! Input events: keyboard keys, trackball motion and click, and the touchscreen.

/// A key press from the T-Deck keyboard (the keyboard sends one ASCII byte per press).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Key {
    /// A printable ASCII character, `0x20..=0x7E`.
    Char(u8),
    /// Enter (`0x0D`).
    Enter,
    /// Backspace (`0x08`).
    Backspace,
    /// Any other non-zero byte, passed through unchanged.
    Other(u8),
}

impl Key {
    /// Decodes one keyboard byte: `0x00` is no key (`None`), `0x0D` Enter, `0x08` Backspace,
    /// `0x20..=0x7E` a character, everything else `Other`.
    pub fn from_keyboard_byte(b: u8) -> Option<Key> {
        match b {
            0x00 => None,
            0x0D => Some(Key::Enter),
            0x08 => Some(Key::Backspace),
            0x20..=0x7E => Some(Key::Char(b)),
            _ => Some(Key::Other(b)),
        }
    }
}

/// The phase of a touch sample.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TouchPhase {
    /// A finger touched the screen.
    Down,
    /// The finger moved while down.
    Move,
    /// The finger lifted; the event carries the last position.
    Up,
}

/// One input event for [`crate::Ui::input`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputEvent {
    /// A key press.
    Key(Key),
    /// Trackball steps. Negative `dx` is left, negative `dy` is up; only the sign is used per event.
    Ball {
        /// Horizontal steps (negative = left).
        dx: i8,
        /// Vertical steps (negative = up).
        dy: i8,
    },
    /// Trackball click.
    Click,
    /// One touch sample (single point). Screen coordinates: `x` 0..320 left to right, `y` 0..240
    /// top to bottom. [`TouchPhase::Up`] carries the last position.
    Touch {
        /// Horizontal position in pixels.
        x: u16,
        /// Vertical position in pixels.
        y: u16,
        /// Down, move or up.
        phase: TouchPhase,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keyboard_bytes() {
        assert_eq!(Key::from_keyboard_byte(0), None);
        assert_eq!(Key::from_keyboard_byte(0x0D), Some(Key::Enter));
        assert_eq!(Key::from_keyboard_byte(0x08), Some(Key::Backspace));
        assert_eq!(Key::from_keyboard_byte(b'a'), Some(Key::Char(b'a')));
        assert_eq!(Key::from_keyboard_byte(0x20), Some(Key::Char(0x20)));
        assert_eq!(Key::from_keyboard_byte(0x7E), Some(Key::Char(0x7E)));
        assert_eq!(Key::from_keyboard_byte(0x7F), Some(Key::Other(0x7F)));
        assert_eq!(Key::from_keyboard_byte(0x1F), Some(Key::Other(0x1F)));
        assert_eq!(Key::from_keyboard_byte(0xFF), Some(Key::Other(0xFF)));
        assert_eq!(Key::from_keyboard_byte(0x0A), Some(Key::Other(0x0A)));
    }
}
