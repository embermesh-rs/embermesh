//! From "open this app" to a running app, as a state machine without I/O.
//!
//! ```text
//! Open -> Read -> not allowed: Ask -> Allow -> [DeleteData ->] Save -> Start
//!              -> allowed: Start
//! ```
//!
//! Two rules hold for every order of inputs:
//!
//! - `Allow` counts only while the user is asked, and only for the package held then.
//! - [`ShelfOut::Start`] comes only from [`Check::Allowed`], or after the approval of that same
//!   package was written.

use alloc::vec::Vec;

use crate::approval::{Approvals, Check, Written};
use crate::cfg::{AppId, Broken, Perms};
use crate::package::{FileBuf, Package};

/// How long the flash has to write an approval, milliseconds. A later success leaves the approval
/// in place, because the user gave it, but the app does not start by itself any more.
pub const SAVE_MS: u64 = 5000;

/// An app as the card gave it.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct ReadApp {
    /// `APP.CFG` and the `.LUA` files.
    pub files: Vec<FileBuf>,
    /// The size of what an app with this id has saved, also when that is damaged; `None` when it has
    /// saved nothing. When the card cannot say, reading has failed.
    pub saved_data: Option<u32>,
}

/// Why an app could not be read.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ReadFail {
    /// The card gave an answer, and the app is not one to open.
    Broken(Broken),
    /// The card is gone, failed, or was changed meanwhile.
    CardStopped,
    /// A backup is being written.
    Busy,
    /// There is no memory for the files.
    NoMemory,
}

/// Why an app did not open.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum OpenFail {
    /// The app is not one to open.
    Broken(Broken),
    /// The card stopped answering, also while saved data was being deleted.
    CardStopped,
    /// A backup is being written.
    Busy,
    /// There is not enough memory.
    NoMemory,
    /// The WiFi has the memory.
    WifiOn,
    /// [`SLOTS`](crate::approval::SLOTS) apps are allowed already.
    ListFull,
    /// The approval could not be saved.
    NotSaved,
}

/// What happened.
#[derive(Debug)]
pub enum ShelfIn {
    /// The user opens an app.
    Open(AppId),
    /// The answer to [`ShelfOut::Read`].
    Read(Result<ReadApp, ReadFail>),
    /// The user allows the app that is asked about.
    Allow {
        /// Delete what an earlier app with this id has saved. It counts only where the page offers
        /// it: for [`Check::New`] with [`ReadApp::saved_data`].
        delete_data: bool,
    },
    /// The user leaves, or the UI needs the screen.
    Cancel,
    /// The answer to [`ShelfOut::DeleteData`]: whether nothing is left.
    Deleted(bool),
    /// The answer to [`ShelfOut::Save`]. It counts only with the same slot and revision.
    Saved(Written),
    /// The time, milliseconds since some moment.
    Tick(u64),
}

/// What to do now.
#[derive(Debug)]
pub enum ShelfOut {
    /// Read this app from the card; answer with [`ShelfIn::Read`].
    Read(AppId),
    /// Delete what this app has saved; answer with [`ShelfIn::Deleted`]. Nothing was allowed yet: a
    /// failure ends the opening.
    DeleteData(AppId),
    /// Write this slot of the approvals ([`Approvals::take_write`]); answer with
    /// [`ShelfIn::Saved`].
    Save {
        /// The slot.
        slot: usize,
        /// Its revision that has to be written.
        revision: u32,
    },
    /// Start this app, with these permissions, which come from its approval.
    Start(Package, Perms),
    /// Nothing.
    Nothing,
}

/// Where the opening is, for the pages about it.
#[derive(Clone, Copy, Debug)]
pub enum ShelfState<'a> {
    /// Nothing is being opened.
    None,
    /// The card is being read.
    Reading(AppId),
    /// The user is asked.
    Ask {
        /// The app.
        package: &'a Package,
        /// [`Check::New`] or [`Check::Changed`].
        check: &'a Check,
        /// [`ReadApp::saved_data`].
        saved_data: Option<u32>,
    },
    /// The user has allowed the app: saved data is being deleted or the approval written.
    Saving(AppId),
    /// The app did not open. Stays until the next [`ShelfIn::Open`] or [`ShelfIn::Cancel`].
    Failed(AppId, OpenFail),
}

/// The state machine. It holds the package from reading to starting.
#[derive(Debug, Default)]
pub struct Shelf {
    _private: (),
}

impl Shelf {
    /// Nothing is being opened.
    pub fn new() -> Self {
        Self::default()
    }

    /// Takes in what happened and says what to do.
    pub fn step(&mut self, i: ShelfIn, a: &mut Approvals) -> ShelfOut {
        let _ = (i, a);
        ShelfOut::Nothing
    }

    /// Where it is.
    pub fn state(&self) -> ShelfState<'_> {
        ShelfState::None
    }
}
