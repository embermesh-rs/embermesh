//! What an app wants to be heard: the types between the firmware's sound driver and whoever asks it to
//! play. The limits are the driver's to check.

/// The most notes in one sequence.
pub const NOTES_MAX: usize = 32;

/// A tone or a pause.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Note {
    /// The pitch in Hz; 0 is a pause.
    pub hz: u16,
    /// The length in ms.
    pub ms: u16,
}

/// Notes to play one after the other.
pub type Notes = heapless::Vec<Note, NOTES_MAX>;

/// What the sound driver is to do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SoundCmd {
    /// Plays these notes, in place of what plays now.
    Play(Notes),
    /// Plays nothing any more.
    Stop,
}
