//! Reading apps from `APPS/` on the card: the list, one app's files, and its assets, all in small
//! steps.
//!
//! ```text
//! APPS/<ID>/APP.CFG      required, 1..=1024 bytes
//! APPS/<ID>/MAIN.LUA     required
//! APPS/<ID>/<NAME>.LUA   further sources
//! APPS/<ID>/<other>      assets
//! ```
//!
//! `<ID>` and the base of a `.LUA` name are `[A-Z0-9][A-Z0-9_-]{0,7}`, as the 8.3 short name. The name
//! of an asset is such a base, alone or with `.` and 1..=3 of `[A-Z0-9_-]`; never `APP.CFG` or
//! `*.LUA`. Every other entry is passed over: folders, hidden and system entries, volume labels, and
//! names such as `UTILIT~1.LUA`. No path is made from a caller's text: a name is checked first and
//! then looked up in the app's own folder.
//!
//! # Steps
//!
//! The card is untrusted, and the caller must not be held up. So one step reads
//!
//! - at most [`READ_STEP`] bytes of files,
//! - at most [`DIR_STEP`] blocks of a directory, whatever is in them, and
//! - follows at most [`LINKS_STEP`] links of a cluster chain, looped or not.
//!
//! A cursor therefore keeps where it is in a directory or a file as a cluster and an offset, and never
//! walks a chain from its start again. No directory or file stays open between two steps. A step may
//! have done nothing but search: go on until it says that it is done.
//!
//! No step reads the card yet: each fails with [`SdError::Fs`].

use alloc::vec::Vec;
use core::fmt;

use embedded_sdmmc::BlockDevice;
use rand_core::CryptoRng;

use crate::store::{SdError, SdStore};

/// The most file data read in one step, bytes.
pub const READ_STEP: usize = 4096;
/// The most blocks of a directory read in one step.
pub const DIR_STEP: u32 = 8;
/// The most links of a cluster chain followed in one step.
pub const LINKS_STEP: u32 = 8;
/// The most blocks of `APPS` or of an app's folder that are looked at. What is beyond is not seen in
/// `APPS`; an app's folder is [`AppReadErr::TooMany`].
pub const DIR_BLOCKS_MAX: u32 = 128;
/// The most entries of `APPS` that are looked at.
pub const APPS_ENTRIES_MAX: u32 = 256;
/// The most entries of an app's folder.
pub const APP_ENTRIES_MAX: u32 = 128;
/// The most `.LUA` files of an app.
pub const LUA_FILES_MAX: u8 = 32;
/// The largest `APP.CFG`, bytes.
pub const CFG_MAX: u32 = 1024;
/// The most bytes in `APP.CFG` and all `.LUA` files together.
pub const CODE_MAX: u32 = 256 * 1024;
/// The largest asset, bytes.
pub const ASSET_MAX: u32 = 1024 * 1024;

/// An app's folder, as the list needs it.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct DirApp {
    /// The folder's name, which is a valid id, NUL padded.
    pub folder: [u8; 8],
    /// The whole `APP.CFG`; `None` when there is none, or it is empty or larger than [`CFG_MAX`].
    pub cfg: Option<Vec<u8>>,
    /// There is a `MAIN.LUA`.
    pub has_main: bool,
    /// Bytes in `APP.CFG` and the `.LUA` files, as the directory says.
    pub code_bytes: u32,
    /// `.LUA` files.
    pub lua_files: u8,
    /// There are more entries, blocks or `.LUA` files than allowed. The numbers above are not
    /// complete then.
    pub too_many: bool,
}

/// Why something of an app could not be read.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum AppReadErr {
    /// The card or its filesystem failed.
    Card(SdError),
    /// There is no such folder or asset, or its name is not allowed.
    NotFound,
    /// More entries, blocks or `.LUA` files than allowed.
    TooMany,
    /// More than [`CODE_MAX`] bytes of code, or an asset larger than [`ASSET_MAX`].
    TooBig,
    /// There is no memory for the files.
    NoMemory,
    /// A file is not what the directory said in an earlier step.
    Changed,
}

impl fmt::Display for AppReadErr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Card(e) => return e.fmt(f),
            Self::NotFound => "no such app or asset",
            Self::TooMany => "too many files in the app",
            Self::TooBig => "app or asset too large",
            Self::NoMemory => "no memory for the app",
            Self::Changed => "the app changed while it was read",
        })
    }
}

impl core::error::Error for AppReadErr {}

impl From<SdError> for AppReadErr {
    fn from(e: SdError) -> Self {
        Self::Card(e)
    }
}

/// Whether `b` is `[A-Z0-9][A-Z0-9_-]{0,7}`.
fn is_base(b: &[u8]) -> bool {
    (1..=8).contains(&b.len()) && b[0] != b'_' && b[0] != b'-' && b.iter().all(|&c| is_char(c))
}

fn is_char(c: u8) -> bool {
    c.is_ascii_uppercase() || c.is_ascii_digit() || c == b'_' || c == b'-'
}

/// A NUL padded id as the base of a short name (space padded); `None` if it is none.
pub(crate) fn id_base(id: &[u8; 8]) -> Option<[u8; 8]> {
    let len = id.iter().position(|&c| c == 0).unwrap_or(8);
    if !is_base(&id[..len]) || id[len..].iter().any(|&c| c != 0) {
        return None;
    }
    let mut b = [b' '; 8];
    b[..len].copy_from_slice(&id[..len]);
    Some(b)
}

/// A walk over the app folders ([`SdStore::apps_begin`]).
#[derive(Debug)]
pub struct AppsCursor {
    _private: (),
}

impl AppsCursor {
    /// `APPS` holds more than was looked at ([`APPS_ENTRIES_MAX`], [`DIR_BLOCKS_MAX`]). Final when the
    /// walk is done.
    pub fn more(&self) -> bool {
        false
    }
}

/// One app's `APP.CFG` and sources on their way into memory ([`SdStore::app_begin`]).
#[derive(Debug)]
pub struct AppCursor {
    _private: (),
}

/// A place in an asset ([`SdStore::asset_begin`]). Kept for the next read, it saves the search, and
/// reading on from there follows no chain again.
#[derive(Debug)]
pub struct AssetCursor {
    _private: (),
}

impl<D: BlockDevice, R: CryptoRng> SdStore<D, R> {
    /// Starts a walk over the app folders. Reads nothing yet.
    pub fn apps_begin(&self) -> AppsCursor {
        AppsCursor { _private: () }
    }

    /// Goes on with the walk; hands at most one app to `f`. `Ok(true)`: there is more to do. A card
    /// without `APPS` has no apps, which is no error.
    ///
    /// # Errors
    ///
    /// [`SdError`]; the walk is over then.
    pub fn apps_step(
        &mut self,
        c: &mut AppsCursor,
        f: &mut dyn FnMut(DirApp),
    ) -> Result<bool, SdError> {
        let _ = (c, f);
        Err(SdError::Fs)
    }

    /// Starts reading the app in `folder` (NUL padded). Reads nothing yet.
    ///
    /// # Errors
    ///
    /// [`AppReadErr::NotFound`] when `folder` is not a name an app can have. That there is no such
    /// folder shows in [`SdStore::app_step`].
    pub fn app_begin(&mut self, folder: [u8; 8]) -> Result<AppCursor, AppReadErr> {
        let _ = folder;
        Err(AppReadErr::Card(SdError::Fs))
    }

    /// Reads on. `Ok(true)`: there is more to do. All limits are checked before memory is taken, and
    /// running out of memory is an error, never a panic.
    ///
    /// # Errors
    ///
    /// See [`AppReadErr`]; the reading is over then.
    pub fn app_step(&mut self, c: &mut AppCursor) -> Result<bool, AppReadErr> {
        let _ = c;
        Err(AppReadErr::Card(SdError::Fs))
    }

    /// The files, once [`SdStore::app_step`] has returned `Ok(false)`: names as in the directory
    /// (`MAIN.LUA`), NUL padded. Two files can have one name on a crafted card: the caller refuses
    /// that.
    pub fn app_finish(c: AppCursor) -> Vec<([u8; 12], Vec<u8>)> {
        let _ = c;
        Vec::new()
    }

    /// Starts reading the asset `name` (uppercase, `TILES.BIN`) of the app in `folder`. Reads nothing
    /// yet.
    ///
    /// # Errors
    ///
    /// [`AppReadErr::NotFound`] when a name is not allowed.
    pub fn asset_begin(&mut self, folder: [u8; 8], name: &[u8]) -> Result<AssetCursor, AppReadErr> {
        let _ = (folder, name);
        Err(AppReadErr::Card(SdError::Fs))
    }

    /// Goes towards `offset` and fills `out` from there, at most [`READ_STEP`] bytes of it. The bytes
    /// read, 0 at or past the end; `None`: there is more to do, call it again with the same `offset`.
    ///
    /// # Errors
    ///
    /// See [`AppReadErr`]; the cursor is of no more use then.
    pub fn asset_step(
        &mut self,
        c: &mut AssetCursor,
        offset: u32,
        out: &mut [u8],
    ) -> Result<Option<usize>, AppReadErr> {
        let _ = (c, offset, out);
        Err(AppReadErr::Card(SdError::Fs))
    }
}
