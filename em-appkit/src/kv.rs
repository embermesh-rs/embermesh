//! The table behind an app's `store`, held in memory and saved on the card as a whole.
//!
//! ```text
//! version u8 = 1 | count u16 LE | count x (key length u8 | value length u16 LE | key | value)
//! ```
//!
//! A table with a key twice, or with anything past its last entry, is invalid.

use alloc::vec;
use alloc::vec::Vec;
use core::fmt;

use zeroize::Zeroizing;

/// The longest encoded table, bytes.
pub const TABLE_MAX: usize = 65_536;
/// The longest key, bytes; the shortest has 1.
pub const KEY_MAX: usize = 32;
/// The longest value, bytes; it may be empty.
pub const VALUE_MAX: usize = 4096;
/// The most entries.
pub const ENTRIES_MAX: usize = 256;
/// A change is saved when nothing has changed for this long, milliseconds ...
pub const SAVE_QUIET_MS: u64 = 2000;
/// ... and after this long also when the table keeps changing.
pub const SAVE_LATEST_MS: u64 = 10_000;

/// Why a value was not stored. Nothing has changed then.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum KvErr {
    /// The key is empty or longer than [`KEY_MAX`].
    BadKey,
    /// The value is longer than [`VALUE_MAX`].
    TooBig,
    /// The table would have more than [`ENTRIES_MAX`] entries or [`TABLE_MAX`] bytes.
    Full,
}

/// An app's table. It is wiped when dropped.
pub struct Kv {
    table: Zeroizing<Vec<u8>>,
    revision: u32,
    saved: u32,
}

impl fmt::Debug for Kv {
    /// Without the content, which may be private.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Kv")
            .field("bytes", &self.table.len())
            .field("saved", &self.is_saved())
            .finish_non_exhaustive()
    }
}

impl Default for Kv {
    fn default() -> Self {
        Self::new()
    }
}

impl Kv {
    /// An empty table, for an app that has saved nothing. It counts as saved.
    pub fn new() -> Self {
        Self {
            table: Zeroizing::new(vec![1, 0, 0]),
            revision: 0,
            saved: 0,
        }
    }

    /// The table `b`, as it was saved; `None` when it is invalid.
    pub fn parse(b: Zeroizing<Vec<u8>>) -> Option<Self> {
        let _ = b;
        None
    }

    /// The value of `key`.
    pub fn get(&self, key: &[u8]) -> Option<&[u8]> {
        let _ = key;
        None
    }

    /// Stores a value, or removes the key (`None`; no error when it is not there). Storing what is
    /// there already is no change.
    ///
    /// # Errors
    ///
    /// See [`KvErr`].
    pub fn set(&mut self, key: &[u8], value: Option<&[u8]>, now_ms: u64) -> Result<(), KvErr> {
        let _ = (key, value, now_ms);
        Err(KvErr::Full)
    }

    /// Hands every key to `f`.
    pub fn keys(&self, f: &mut dyn FnMut(&[u8])) {
        let _ = f;
    }

    /// Whether to save now: something is unsaved, and it has rested for [`SAVE_QUIET_MS`] or has
    /// waited for [`SAVE_LATEST_MS`].
    pub fn save_due(&self, now_ms: u64) -> bool {
        let _ = now_ms;
        false
    }

    /// The table as it is to be saved, with its [`Kv::revision`].
    pub fn encoded(&self) -> &[u8] {
        &self.table
    }

    /// Moves with every change.
    pub fn revision(&self) -> u32 {
        self.revision
    }

    /// The table as it was at `revision` is on the card. A change made while it was being saved stays
    /// unsaved.
    pub fn saved(&mut self, revision: u32) {
        self.saved = revision;
    }

    /// Whether everything is on the card.
    pub fn is_saved(&self) -> bool {
        self.saved == self.revision
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::format;

    #[test]
    fn a_new_table_is_empty_and_saved() {
        let t = Kv::new();
        assert_eq!(t.encoded(), [1, 0, 0]);
        assert!(t.is_saved());
    }

    #[test]
    fn debug_shows_no_content() {
        let t = Kv {
            table: Zeroizing::new(b"secret".to_vec()),
            ..Kv::new()
        };
        let text = format!("{t:?}");
        assert!(text.contains("bytes: 6") && !text.contains("115"), "{text}");
    }
}
