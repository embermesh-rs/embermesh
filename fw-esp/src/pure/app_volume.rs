//! How loud apps are, and its small file in the internal flash.
//!
//! The file is four bytes: `S`, 1 for this format, the number of the [`Level`], and the same number with
//! all its bits turned round. Everything else, a longer file too, reads as [`Level::Low`]: too quiet does
//! no harm.
//!
//! The UI task sets a level ([`Volume::set`]), which holds from then on. The mesh loop writes it
//! ([`Volume::take_file`], [`Volume::written`]). When that fails, the level goes back to the one in the
//! flash, and the user reads that the new one was not saved.

use super::app_tone::Level;

/// The bytes of the file.
pub const FILE: usize = 4;

/// The first two of them.
const HEAD: [u8; 2] = [b'S', 1];

const fn encode(level: Level) -> [u8; FILE] {
    let n = level as u8;
    [HEAD[0], HEAD[1], n, !n]
}

fn decode(file: &[u8]) -> Option<Level> {
    let [a, b, n, inverse] = *file else {
        return None;
    };
    if [a, b] != HEAD || inverse != !n {
        return None;
    }
    Level::from_number(n)
}

/// The last change is not over yet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Busy;

/// The volume of apps.
#[derive(Debug)]
pub struct Volume {
    /// In the flash.
    saved: Level,
    /// To be written there.
    wanted: Option<Level>,
    /// The mesh loop has it.
    taken: bool,
    /// How the last [`Volume::set`] went, until somebody has asked.
    result: Option<bool>,
    /// Moves up with every change.
    rev: u32,
}

impl Volume {
    /// The level of a node that was never told one.
    pub const fn new() -> Self {
        Self {
            saved: Level::Low,
            wanted: None,
            taken: false,
            result: None,
            rev: 0,
        }
    }

    /// The level in this file, which is empty when there is none.
    pub fn load(file: &[u8]) -> Self {
        Self {
            saved: decode(file).unwrap_or_default(),
            ..Self::new()
        }
    }

    /// How loud it is now.
    pub fn level(&self) -> Level {
        self.wanted.unwrap_or(self.saved)
    }

    /// Moves up whenever [`Volume::level`] may have changed.
    pub fn rev(&self) -> u32 {
        self.rev
    }

    /// From now on it is this loud. How the saving went is in [`Volume::take_result`].
    ///
    /// # Errors
    ///
    /// When the last level is not saved yet, or nobody has asked how that went.
    pub fn set(&mut self, level: Level) -> Result<(), Busy> {
        if self.wanted.is_some() || self.result.is_some() {
            return Err(Busy);
        }
        if level == self.saved {
            // The flash wears.
            self.result = Some(true);
        } else {
            self.wanted = Some(level);
            self.rev = self.rev.wrapping_add(1);
        }
        Ok(())
    }

    /// The file, once, when it has to be written.
    pub fn take_file(&mut self) -> Option<[u8; FILE]> {
        let level = self.wanted.filter(|_| !self.taken)?;
        self.taken = true;
        Some(encode(level))
    }

    /// Whether the file from [`Volume::take_file`] was written. There is no second try.
    pub fn written(&mut self, ok: bool) {
        if !core::mem::take(&mut self.taken) {
            return;
        }
        let Some(level) = self.wanted.take() else {
            return;
        };
        if ok {
            self.saved = level;
        }
        self.result = Some(ok);
        self.rev = self.rev.wrapping_add(1);
    }

    /// Whether the last level was saved, once.
    pub fn take_result(&mut self) -> Option<bool> {
        self.result.take()
    }

    /// Whether [`Volume::take_result`] has something.
    pub fn has_result(&self) -> bool {
        self.result.is_some()
    }

    /// A factory reset: nothing is written any more, and the level is that of a new node. The answer to a
    /// write from before does not count.
    pub fn forget(&mut self) {
        *self = Self {
            rev: self.rev.wrapping_add(1),
            ..Self::new()
        };
    }
}

impl Default for Volume {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LEVELS: [Level; 4] = [Level::Off, Level::Low, Level::Medium, Level::High];

    #[test]
    fn a_level_comes_back_from_its_file() {
        assert_eq!(encode(Level::High), [b'S', 1, 3, 0xFC]);
        for level in LEVELS {
            assert_eq!(Volume::load(&encode(level)).level(), level);
        }
    }

    #[test]
    fn anything_else_is_low() {
        let good = encode(Level::High);
        // Every single bit counts.
        for bit in 0..FILE * 8 {
            let mut bad = good;
            bad[bit / 8] ^= 1 << (bit % 8);
            assert_eq!(Volume::load(&bad).level(), Level::Low, "{bad:?}");
        }
        for bad in [
            &[][..],
            &good[..3],
            &[b'S', 1, 3, 0xFC, 0],
            // No such level.
            &[b'S', 1, 4, 0xFB],
            &[b'S', 1, 0xFF, 0],
            // Another format.
            &[b'S', 2, 3, 0xFC],
            // What an erased or a cleared flash has.
            &[0xFF; 4],
            &[0; 4],
        ] {
            assert_eq!(Volume::load(bad).level(), Level::Low, "{bad:?}");
        }
    }

    #[test]
    fn a_new_level_holds_at_once_and_is_written_once() {
        let mut v = Volume::load(&encode(Level::Medium));
        assert_eq!(v.take_file(), None);
        let rev = v.rev();
        assert_eq!(v.set(Level::High), Ok(()));
        assert_eq!(v.level(), Level::High);
        assert_ne!(v.rev(), rev);
        assert_eq!(v.take_result(), None);
        assert_eq!(v.take_file(), Some(encode(Level::High)));
        assert_eq!(v.take_file(), None);
        // One at a time.
        assert_eq!(v.set(Level::Off), Err(Busy));
        v.written(true);
        assert_eq!(v.set(Level::Off), Err(Busy), "nobody has heard of it yet");
        assert!(v.has_result());
        assert_eq!((v.take_result(), v.take_result()), (Some(true), None));
        assert_eq!((v.level(), v.take_file()), (Level::High, None));
        assert_eq!(v.set(Level::Off), Ok(()));
    }

    #[test]
    fn a_level_that_was_not_written_does_not_stay() {
        let mut v = Volume::load(&encode(Level::Medium));
        assert_eq!(v.set(Level::High), Ok(()));
        assert!(v.take_file().is_some());
        let rev = v.rev();
        v.written(false);
        assert_eq!(v.take_result(), Some(false));
        assert_eq!((v.level(), v.take_file()), (Level::Medium, None));
        assert_ne!(v.rev(), rev);
        assert_eq!(v.set(Level::High), Ok(()), "the user may try again");
        assert!(v.take_file().is_some());
    }

    #[test]
    fn the_same_level_is_not_written_again() {
        let mut v = Volume::new();
        assert_eq!(v.set(Level::Low), Ok(()));
        assert_eq!((v.take_file(), v.take_result()), (None, Some(true)));
    }

    #[test]
    fn a_factory_reset_leaves_nothing_to_write() {
        for taken in [false, true] {
            let mut v = Volume::load(&encode(Level::High));
            assert_eq!(v.set(Level::Medium), Ok(()));
            if taken {
                assert!(v.take_file().is_some());
            }
            let rev = v.rev();
            v.forget();
            assert_ne!(v.rev(), rev);
            v.written(true);
            assert_eq!((v.level(), v.take_file()), (Level::Low, None));
            assert_eq!(v.take_result(), None);
        }
    }

    #[test]
    fn an_answer_that_belongs_to_no_write_changes_nothing() {
        let mut v = Volume::new();
        assert_eq!(v.set(Level::High), Ok(()));
        v.written(false);
        assert_eq!(v.take_file(), Some(encode(Level::High)));
    }
}
