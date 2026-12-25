//! `sound.play` and `sound.stop`: the types between an app and the firmware's sound driver, and the one
//! rule for what may be played. The dispatcher asks it before it takes a sequence, and the driver again
//! before it plays one.

use core::ops::RangeInclusive;

use em_appkit::value::{Reader, Value};

use super::{BAD, No};

/// The most notes in one sequence.
pub const NOTES_MAX: usize = 32;
/// The lowest and the highest tone, Hz.
pub const NOTE_HZ: RangeInclusive<u16> = 100..=4_000;
/// The shortest and the longest note, ms.
pub const NOTE_MS: RangeInclusive<u16> = 10..=2_000;
/// The longest sequence, ms.
pub const NOTES_TOTAL_MS: u32 = 10_000;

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

/// Why a sequence is not played.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BadNotes {
    /// It has no notes, or more than [`NOTES_MAX`].
    Count,
    /// A tone is not in [`NOTE_HZ`].
    Hz,
    /// A note is not in [`NOTE_MS`].
    Ms,
    /// All of it is longer than [`NOTES_TOTAL_MS`].
    Total,
}

/// Whether this sequence can be played.
pub fn check_notes(notes: &[Note]) -> Result<(), BadNotes> {
    if notes.is_empty() || notes.len() > NOTES_MAX {
        return Err(BadNotes::Count);
    }
    let mut total = 0_u32;
    for note in notes {
        if note.hz != 0 && !NOTE_HZ.contains(&note.hz) {
            return Err(BadNotes::Hz);
        }
        if !NOTE_MS.contains(&note.ms) {
            return Err(BadNotes::Ms);
        }
        total = total
            .checked_add(u32::from(note.ms))
            .filter(|t| *t <= NOTES_TOTAL_MS)
            .ok_or(BadNotes::Total)?;
    }
    Ok(())
}

/// The notes in the request of `sound.play`: one argument, a list of `{hz, ms}`. Takes no memory, and
/// stops at the first thing that is wrong.
pub(super) fn notes(request: &[u8]) -> Result<Notes, No> {
    let mut r = Reader::new(request);
    if r.value()? != Value::Array(1) {
        return Err(BAD);
    }
    let Value::Array(count) = r.value()? else {
        return Err(BAD);
    };
    let mut notes = Notes::new();
    for _ in 0..count {
        if r.value()? != Value::Array(2) {
            return Err(BAD);
        }
        let (Value::Int(hz), Value::Int(ms)) = (r.value()?, r.value()?) else {
            return Err(BAD);
        };
        let hz = u16::try_from(hz).map_err(|_| BAD)?;
        let ms = u16::try_from(ms).map_err(|_| BAD)?;
        // One more than there is room for ends it.
        notes.push(Note { hz, ms }).map_err(|_| BAD)?;
    }
    r.finish()?;
    check_notes(&notes).map_err(|_| BAD)?;
    Ok(notes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec::Vec;

    #[test]
    fn sequences_are_checked() {
        let n = |hz, ms| Note { hz, ms };
        assert_eq!(check_notes(&[]), Err(BadNotes::Count));
        assert_eq!(
            check_notes(&[n(440, 10); NOTES_MAX + 1]),
            Err(BadNotes::Count)
        );
        assert_eq!(check_notes(&[n(440, 10); NOTES_MAX]), Ok(()));
        assert_eq!(
            check_notes(&[n(100, 10), n(0, 2_000), n(4_000, 2_000)]),
            Ok(())
        );
        assert_eq!(check_notes(&[n(440, 100), n(99, 100)]), Err(BadNotes::Hz));
        assert_eq!(check_notes(&[n(4_001, 100)]), Err(BadNotes::Hz));
        assert_eq!(check_notes(&[n(440, 9)]), Err(BadNotes::Ms));
        assert_eq!(check_notes(&[n(0, 2_001)]), Err(BadNotes::Ms));
        assert_eq!(check_notes(&[n(440, 2_000); 5]), Ok(()));
        let mut long = Vec::from([n(440, 2_000); 5]);
        long.push(n(0, 10));
        assert_eq!(check_notes(&long), Err(BadNotes::Total));
        assert_eq!(
            check_notes(&[n(440, u16::MAX); NOTES_MAX]),
            Err(BadNotes::Ms)
        );
    }
}
