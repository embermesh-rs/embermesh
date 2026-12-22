//! Which apps the user has allowed: a fixed number of records, one small file each in the node's
//! internal flash.
//!
//! | offset | size | field |
//! |---|---|---|
//! | 0 | 4 | `"EMLA"` |
//! | 4 | 1 | format, 1 |
//! | 5 | 1 | 1: allowed, 0: empty |
//! | 6 | 2 | permissions, LE |
//! | 8 | 8 | id, NUL padded |
//! | 16 | 24 | name, NUL padded |
//! | 40 | 12 | version, NUL padded |
//! | 52 | 32 | hash |
//! | 84 | 4 | zero |
//! | 88 | 8 | the first 8 bytes of SHA-256 over bytes 0..88 |
//!
//! The last field finds damage. It does not authenticate: whoever can write the internal flash owns
//! the node anyway.
//!
//! # Writing
//!
//! Each slot has a revision, which [`Approvals::put`] and [`Approvals::remove`] raise, and a flag
//! that it has to be written. The task that writes takes the slot's state at that moment
//! ([`Approvals::take_write`]) and hands the result back with the same slot and revision
//! ([`Approvals::written`]). So a result that comes late never counts for another app, and of two
//! changes to one slot the newer one is written last.

use alloc::boxed::Box;

use crate::cfg::{AppId, NAME_MAX, Perms, VERSION_MAX};
use crate::package::Package;

/// The most apps that can be allowed.
pub const SLOTS: usize = 16;
/// Bytes in a record.
pub const RECORD: usize = 96;

/// An app the user has allowed: these bytes, with these permissions.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Approval {
    /// The app.
    pub id: AppId,
    /// Its name, for the list of allowed apps.
    pub name: heapless::String<NAME_MAX>,
    /// Its version, to say what a changed app was before.
    pub version: heapless::String<VERSION_MAX>,
    /// What it may do. A running app's permissions come from here, not from its files.
    pub perms: Perms,
    /// [`Package::hash`] of what the user allowed.
    pub hash: [u8; 32],
}

/// All slots are in use.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Full;

/// A slot's state on its way to the flash.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Write {
    /// The slot, below [`SLOTS`].
    pub slot: usize,
    /// The slot's revision that `record` holds.
    pub revision: u32,
    /// The file's content.
    pub record: [u8; RECORD],
}

/// What became of a [`Write`].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Written {
    /// [`Write::slot`].
    pub slot: usize,
    /// [`Write::revision`].
    pub revision: u32,
    /// The record is in the flash.
    pub ok: bool,
}

/// What the approvals say about a package.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Check {
    /// It is allowed, with these permissions: id, permissions and all 32 bytes of the hash are those
    /// of its record.
    Allowed(Perms),
    /// No app with this id is allowed.
    New,
    /// An app with this id is allowed, but it is not this one.
    Changed {
        /// The allowed app's version.
        version: heapless::String<VERSION_MAX>,
        /// The allowed app's permissions.
        perms: Perms,
    },
}

/// The approvals, at most one for each id.
#[derive(Debug)]
pub struct Approvals {
    slots: Box<[Option<Approval>; SLOTS]>,
}

impl Default for Approvals {
    fn default() -> Self {
        Self::new()
    }
}

impl Approvals {
    /// No app is allowed.
    pub fn new() -> Self {
        Self {
            slots: Box::new([const { None }; SLOTS]),
        }
    }

    /// Reads every slot: `slots` fills the buffer with a slot's file and returns the file's length (0
    /// without one). The buffer has one byte more than a record, so that a longer file shows.
    ///
    /// Anything not exactly right leaves the slot empty. When two slots have one id, both are empty.
    pub fn load(slots: &mut dyn FnMut(usize, &mut [u8; RECORD + 1]) -> usize) -> Self {
        let _ = slots;
        Self::new()
    }

    /// Whether `p` is allowed.
    pub fn check(&self, p: &Package) -> Check {
        let _ = p;
        Check::New
    }

    /// Allows an app: in the slot its id has already, or in an empty one. The slot, which now has to
    /// be written.
    ///
    /// # Errors
    ///
    /// [`Full`] when neither is there. Nothing changes then.
    pub fn put(&mut self, a: Approval) -> Result<usize, Full> {
        let _ = a;
        Err(Full)
    }

    /// Ends an approval at once. The slot, which now has to be written; `None` when there was none.
    pub fn remove(&mut self, id: &AppId) -> Option<usize> {
        let _ = id;
        None
    }

    /// The apps that are allowed, by slot.
    pub fn iter(&self) -> impl Iterator<Item = &Approval> {
        self.slots.iter().flatten()
    }

    /// The record of a slot as it is now. An empty slot has a record too, which says so.
    pub fn encode(&self, slot: usize) -> [u8; RECORD] {
        let _ = slot;
        [0; RECORD]
    }

    /// The revision of a slot: it is higher after each change.
    pub fn revision(&self, slot: usize) -> u32 {
        let _ = slot;
        0
    }

    /// The next slot that has to be written, as it is now. It has to be written again only after
    /// another change, or when the write fails and the caller repeats the change.
    pub fn take_write(&mut self) -> Option<Write> {
        None
    }

    /// The result of a write. When the slot has changed since, nothing happens. A failure takes back
    /// an approval that [`Approvals::put`] gave, because the user is told that it was not saved; an
    /// approval that [`Approvals::remove`] ended stays ended until the node restarts.
    pub fn written(&mut self, w: Written) {
        let _ = w;
    }

    /// Forgets all approvals and all writes that wait, so that none lands after a factory reset.
    pub fn forget(&mut self) {
        *self = Self::new();
    }
}
