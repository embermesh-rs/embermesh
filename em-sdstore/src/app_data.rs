//! What apps save: one encrypted table for each app id, in the identity folder as `<ID>.AP0` and
//! `<ID>.AP1`, which are written in turns.
//!
//! ```text
//! key    = HKDF-Expand-SHA256(DEK, "embermesh/sd/v1/app-data" || id[8], 32)
//! header = "EMAPD1\0\0" | id[8] | generation u64 LE | len u32 LE | save_id[16] | zeros to 512 bytes
//! block  = nonce[24] | ciphertext[472] | tag[16]
//! AD     = "EMSDv1" | kind u8 = 4 | id[8] | generation u64 LE | len u32 LE | save_id[16] |
//!          index u32 LE | final u8                                                      (48 bytes)
//! ```
//!
//! Block 0 is the plain header. Blocks 1..=n are sealed like those of the other files, with a fresh
//! random nonce each: `n = max(1, ceil(len / 472))`, zero padded; `index` is the block's, and `final`
//! is 1 for block n only. `save_id` is drawn anew for every save, so that blocks of two saves never fit
//! together, also when they have the same generation. The `id` in the AD is the one asked for, never
//! the one in the header.
//!
//! # Loading
//!
//! - The file with the higher generation in its header is tried first, then the other one. A header's
//!   length must be at most [`MAX`] and fit the file before memory is taken.
//! - An error of the card is an error of the load. It never leads to the other file.
//! - When the newer file's header is not zero and a block fails, the older data is given with
//!   [`Loaded::Data`]`::older`, and the user is told.
//! - Without `.AP1`, an `.AP0` that is empty or has a zero header is a first save that was cut:
//!   nothing is saved.
//!
//! # Saving
//!
//! Into the file that was not loaded, the first time into `.AP0`: its header is zeroed and flushed, the
//! blocks are written and flushed, then the header. A cut at any point leaves the other file as it
//! was. A save needs the [`DataSlot`] of a load that worked, so after an error of the card or with
//! damaged data there is nothing to save with.
//!
//! That an older pair of files was put back is not noticed.
//!
//! Every step reads and writes at most [`DATA_STEP`] blocks, and follows at most
//! [`apps::LINKS_STEP`](crate::apps::LINKS_STEP) links of a chain. No step touches the card yet: each
//! fails with [`SdError::Fs`].

use alloc::vec::Vec;
use core::fmt;

use embedded_sdmmc::BlockDevice;
use rand_core::CryptoRng;
use zeroize::Zeroizing;

use crate::store::{SdError, SdStore};

/// The largest table, bytes.
pub const MAX: usize = 65_536;
/// The most blocks read or written in one step.
pub const DATA_STEP: u32 = 8;

/// Where the next save of an app's data goes: the app, the file, and the generation, which follows an
/// authenticated one. Only a load that worked or a finished save gives one.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct DataSlot {
    _private: (),
}

/// What an app has saved.
pub enum Loaded {
    /// Nothing.
    None(DataSlot),
    /// This table.
    Data {
        /// The table.
        table: Zeroizing<Vec<u8>>,
        /// It is an older one, because the newest is damaged.
        older: bool,
        /// For the next save.
        slot: DataSlot,
    },
    /// Something that does not authenticate. It is never overwritten; the user can delete it.
    Damaged,
}

impl fmt::Debug for Loaded {
    /// Without the content, which may be private.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::None(_) => f.write_str("None"),
            Self::Data { table, older, .. } => f
                .debug_struct("Data")
                .field("bytes", &table.len())
                .field("older", older)
                .finish_non_exhaustive(),
            Self::Damaged => f.write_str("Damaged"),
        }
    }
}

/// A load in progress ([`SdStore::app_data_load`]).
#[derive(Debug)]
pub struct DataCursor {
    _private: (),
}

/// A save in progress ([`SdStore::app_data_save`]). Dropped before its end, it is a save that was cut.
#[derive(Debug)]
pub struct DataSave {
    _private: (),
}

/// The size being looked up ([`SdStore::app_data_size`]).
#[derive(Debug)]
pub struct DataSize {
    _private: (),
}

/// A deletion in progress ([`SdStore::app_data_delete`]).
#[derive(Debug)]
pub struct DataDelete {
    _private: (),
}

impl<D: BlockDevice, R: CryptoRng> SdStore<D, R> {
    /// Starts loading what the app `id` (NUL padded) has saved. Reads nothing yet.
    pub fn app_data_load(&mut self, id: [u8; 8]) -> DataCursor {
        let _ = id;
        DataCursor { _private: () }
    }

    /// Reads on. `None`: there is more to do.
    ///
    /// # Errors
    ///
    /// [`SdError`] when the card fails. The app's data must not be saved in this session then.
    pub fn app_data_load_step(&mut self, c: &mut DataCursor) -> Result<Option<Loaded>, SdError> {
        let _ = c;
        Err(SdError::Fs)
    }

    /// Starts saving `data` as the app's whole table. Writes nothing yet. A save that failed can be
    /// repeated with the same `slot`.
    ///
    /// # Errors
    ///
    /// [`SdError::RollbackPending`] while the store is read-only, [`SdError::Full`] for more than
    /// [`MAX`] bytes.
    pub fn app_data_save(
        &mut self,
        slot: DataSlot,
        data: Zeroizing<Vec<u8>>,
    ) -> Result<DataSave, SdError> {
        let _ = (slot, data);
        Err(SdError::Fs)
    }

    /// Writes on. `None`: there is more to do; else the table is on the card, and the next save uses
    /// this slot.
    ///
    /// # Errors
    ///
    /// [`SdError`]; the save is over then, and what was saved before is still there.
    pub fn app_data_save_step(&mut self, s: &mut DataSave) -> Result<Option<DataSlot>, SdError> {
        let _ = s;
        Err(SdError::Fs)
    }

    /// Starts looking up how much the app `id` has saved. Reads nothing yet.
    pub fn app_data_size(&mut self, id: [u8; 8]) -> DataSize {
        let _ = id;
        DataSize { _private: () }
    }

    /// Looks on. `None`: there is more to do; else the bytes of the newest table as its header says,
    /// which nothing has authenticated. 0 only when there is nothing: damaged data counts as at least
    /// one byte.
    ///
    /// # Errors
    ///
    /// [`SdError`].
    pub fn app_data_size_step(&mut self, s: &mut DataSize) -> Result<Option<u32>, SdError> {
        let _ = s;
        Err(SdError::Fs)
    }

    /// Starts deleting all that the app `id` has saved, damaged or not. Deletes nothing yet. Every
    /// [`DataSlot`] of this app is of no more use: load again.
    ///
    /// # Errors
    ///
    /// [`SdError::RollbackPending`] while the store is read-only.
    pub fn app_data_delete(&mut self, id: [u8; 8]) -> Result<DataDelete, SdError> {
        let _ = id;
        Err(SdError::Fs)
    }

    /// Deletes on: the file with the lower generation first, so that a cut never brings older data
    /// back. `Ok(false)`: nothing is left. Nothing to delete is no error.
    ///
    /// # Errors
    ///
    /// [`SdError`]; something may be left then.
    pub fn app_data_delete_step(&mut self, d: &mut DataDelete) -> Result<bool, SdError> {
        let _ = d;
        Err(SdError::Fs)
    }
}
