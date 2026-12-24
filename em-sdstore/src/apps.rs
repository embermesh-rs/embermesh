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
//! Before a step reads from a file, it reads the block with the file's directory entry again, and
//! fails if that has changed. So a step reads at most 17 blocks: 8 of a file (or a directory), 8 of
//! the FAT, and that one.

use alloc::vec::Vec;
use core::fmt;

use embedded_sdmmc::BlockDevice;
use rand_core::CryptoRng;

use crate::crypto::BLOCK;
use crate::fat::Geom;
use crate::store::{SdError, SdStore};
use crate::walk::{ChainPos, DirScan, Entry, Next, Walk};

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

/// `APPS` as a short name.
const APPS: [u8; 11] = *b"APPS       ";
/// `APP.CFG` as a short name.
const CFG: [u8; 11] = *b"APP     CFG";
/// Blocks of a file in one step.
const FILE_STEP: usize = READ_STEP / BLOCK;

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

/// The base of a short name without its padding, if it is one an app or its files can have.
fn base(name: &[u8; 11]) -> Option<&[u8]> {
    let len = name[..8].iter().position(|&c| c == b' ').unwrap_or(8);
    let padded = name[len..8].iter().all(|&c| c == b' ');
    Some(&name[..len]).filter(|b| padded && is_base(b))
}

/// The id of the app folder `e`, NUL padded.
fn app_folder(e: &Entry) -> Option<[u8; 8]> {
    let name = e.name();
    if !e.is_dir() || !e.is_shown() || name[8..] != *b"   " {
        return None;
    }
    let b = base(&name)?;
    let mut id = [0; 8];
    id[..b.len()].copy_from_slice(b);
    Some(id)
}

/// Whether `e` is a file that goes into memory: `APP.CFG` or a source.
fn is_code(e: &Entry) -> bool {
    let name = e.name();
    e.is_file() && e.is_shown() && (name == CFG || (name[8..] == *b"LUA" && base(&name).is_some()))
}

/// The short name of the asset `name` (`TILES.BIN`), if it is one an asset can have.
fn asset_name(name: &[u8]) -> Option<[u8; 11]> {
    let dot = name.iter().position(|&c| c == b'.');
    let (b, ext) = match dot {
        Some(at) => (&name[..at], &name[at + 1..]),
        None => (name, &[][..]),
    };
    let ext_ok = match dot {
        Some(_) => (1..=3).contains(&ext.len()) && ext.iter().all(|&c| is_char(c)),
        None => true,
    };
    if !is_base(b) || !ext_ok {
        return None;
    }
    let mut n = [b' '; 11];
    n[..b.len()].copy_from_slice(b);
    n[8..8 + ext.len()].copy_from_slice(ext);
    Some(n).filter(|n| *n != CFG && n[8..] != *b"LUA")
}

/// The name of a source or `APP.CFG` with its dot, NUL padded.
fn file_name(name: &[u8; 11]) -> [u8; 12] {
    let len = name[..8].iter().position(|&c| c == b' ').unwrap_or(8);
    let mut n = [0; 12];
    n[..len].copy_from_slice(&name[..len]);
    n[len] = b'.';
    n[len + 1..len + 4].copy_from_slice(&name[8..]);
    n
}

fn is_dot(e: &Entry) -> bool {
    e.name()[0] == b'.'
}

/// An entry that is looked at, or why there is none.
enum Look {
    Entry(Entry),
    End,
    /// More blocks or entries than allowed.
    TooMany,
    Pause,
}

/// A scan that also counts the entries.
#[derive(Clone, Copy, Debug)]
struct Counted {
    scan: DirScan,
    /// Entries that may still be looked at.
    left: u32,
}

impl Counted {
    fn new(cluster: u32, entries: u32) -> Self {
        Self {
            scan: DirScan::dir(cluster, DIR_BLOCKS_MAX),
            left: entries,
        }
    }

    fn next<D: BlockDevice>(&mut self, w: &mut Walk<'_, D>) -> Result<Look, SdError> {
        loop {
            match self.scan.next(w)? {
                Next::Entry(e) if is_dot(&e) => {}
                Next::Entry(_) if self.left == 0 => return Ok(Look::TooMany),
                Next::Entry(e) => {
                    self.left -= 1;
                    return Ok(Look::Entry(e));
                }
                Next::End => return Ok(Look::End),
                Next::Limit => return Ok(Look::TooMany),
                Next::Pause => return Ok(Look::Pause),
            }
        }
    }
}

/// Looks for `APPS` in the root directory. `Ok(None)`: go on in the next step. `Ok(Some(None))`:
/// there is none in the blocks looked at.
fn find_apps<D: BlockDevice>(
    scan: &mut DirScan,
    w: &mut Walk<'_, D>,
) -> Result<Option<Option<u32>>, SdError> {
    loop {
        match scan.next(w)? {
            Next::Entry(e) if e.name() == APPS && e.is_dir() && e.is_shown() => {
                return Ok(Some(Some(e.cluster(w.geom()))));
            }
            Next::Entry(_) => {}
            Next::End | Next::Limit => return Ok(Some(None)),
            Next::Pause => return Ok(None),
        }
    }
}

/// The way to an app's folder.
#[derive(Clone, Copy, Debug)]
enum Way {
    Root(DirScan),
    Apps(Counted),
}

impl Way {
    fn new(g: &Geom) -> Self {
        Self::Root(DirScan::root(g, DIR_BLOCKS_MAX))
    }

    /// Goes on; the cluster of the folder once it is found.
    fn step<D: BlockDevice>(
        &mut self,
        w: &mut Walk<'_, D>,
        folder: &[u8; 8],
    ) -> Result<Option<u32>, AppReadErr> {
        loop {
            match self {
                Self::Root(scan) => match find_apps(scan, w)? {
                    None => return Ok(None),
                    Some(None) => return Err(AppReadErr::NotFound),
                    Some(Some(c)) => *self = Self::Apps(Counted::new(c, APPS_ENTRIES_MAX)),
                },
                Self::Apps(scan) => match scan.next(w)? {
                    Look::Entry(e) if app_folder(&e) == Some(*folder) => {
                        return Ok(Some(e.cluster(w.geom())));
                    }
                    Look::Entry(_) => {}
                    Look::End | Look::TooMany => return Err(AppReadErr::NotFound),
                    Look::Pause => return Ok(None),
                },
            }
        }
    }
}

/// A file on its way into memory.
#[derive(Debug)]
struct Loading {
    entry: Entry,
    pos: ChainPos,
    data: Vec<u8>,
}

impl Loading {
    fn new(entry: Entry, g: &Geom) -> Self {
        Self {
            pos: ChainPos::new(entry.cluster(g)),
            entry,
            data: Vec::new(),
        }
    }

    /// Takes the memory for all of it. The caller has checked the size.
    fn reserve(&mut self) -> Result<(), AppReadErr> {
        self.data
            .try_reserve_exact(self.entry.size() as usize)
            .map_err(|_| AppReadErr::NoMemory)
    }

    /// Reads on; whether the file is complete.
    fn step<D: BlockDevice>(&mut self, w: &mut Walk<'_, D>) -> Result<bool, AppReadErr> {
        let size = self.entry.size() as usize;
        if self.data.len() < size && w.entry_block(&self.entry)?.is_none() {
            return Err(AppReadErr::Changed);
        }
        for _ in 0..FILE_STEP {
            let left = size - self.data.len();
            if left == 0 {
                break;
            }
            let Some(at) = self.pos.seek(w, (self.data.len() / BLOCK) as u32)? else {
                break;
            };
            let b = w.read(at)?;
            self.data.extend_from_slice(&b[..left.min(BLOCK)]);
        }
        Ok(self.data.len() == size)
    }
}

/// An app folder on its way to the list.
#[derive(Debug)]
struct Listing {
    app: DirApp,
    at: ListAt,
}

#[derive(Debug)]
enum ListAt {
    Files(Counted, Option<Entry>),
    Cfg(Loading),
    Done,
}

impl Listing {
    fn new(folder: [u8; 8], cluster: u32) -> Self {
        Self {
            app: DirApp {
                folder,
                cfg: None,
                has_main: false,
                code_bytes: 0,
                lua_files: 0,
                too_many: false,
            },
            at: ListAt::Files(Counted::new(cluster, APP_ENTRIES_MAX), None),
        }
    }

    /// Goes on; whether the app is complete.
    fn step<D: BlockDevice>(&mut self, w: &mut Walk<'_, D>) -> Result<bool, AppReadErr> {
        match &mut self.at {
            ListAt::Files(scan, cfg) => loop {
                match scan.next(w)? {
                    Look::Entry(e) if is_code(&e) => {
                        let name = e.name();
                        if name == CFG {
                            cfg.get_or_insert(e);
                        } else if self.app.lua_files == LUA_FILES_MAX {
                            self.app.too_many = true;
                        } else {
                            self.app.lua_files += 1;
                            self.app.has_main |= name == *b"MAIN    LUA";
                        }
                        self.app.code_bytes = self.app.code_bytes.saturating_add(e.size());
                    }
                    Look::Entry(_) => {}
                    Look::Pause => return Ok(false),
                    Look::TooMany => self.app.too_many = true,
                    Look::End => {
                        self.at = match cfg.filter(|e| (1..=CFG_MAX).contains(&e.size())) {
                            Some(e) => {
                                let mut file = Loading::new(e, w.geom());
                                file.reserve()?;
                                ListAt::Cfg(file)
                            }
                            None => ListAt::Done,
                        };
                        return Ok(matches!(self.at, ListAt::Done));
                    }
                }
                if self.app.too_many {
                    self.at = ListAt::Done;
                    return Ok(true);
                }
            },
            ListAt::Cfg(file) => {
                if !file.step(w)? {
                    return Ok(false);
                }
                self.app.cfg = Some(core::mem::take(&mut file.data));
                self.at = ListAt::Done;
                Ok(true)
            }
            ListAt::Done => Ok(true),
        }
    }
}

/// A walk over the app folders ([`SdStore::apps_begin`]).
#[derive(Debug)]
pub struct AppsCursor {
    at: AppsAt,
    more: bool,
}

#[derive(Debug)]
enum AppsAt {
    Root(DirScan),
    Apps(Counted, Option<Listing>),
    Done,
}

impl AppsCursor {
    /// `APPS` holds more than was looked at ([`APPS_ENTRIES_MAX`], [`DIR_BLOCKS_MAX`]). Final when the
    /// walk is done.
    pub fn more(&self) -> bool {
        self.more
    }

    fn step<D: BlockDevice>(&mut self, w: &mut Walk<'_, D>) -> Result<Option<DirApp>, SdError> {
        loop {
            match &mut self.at {
                AppsAt::Root(scan) => match find_apps(scan, w)? {
                    None => return Ok(None),
                    Some(None) => self.at = AppsAt::Done,
                    Some(Some(c)) => {
                        self.at = AppsAt::Apps(Counted::new(c, APPS_ENTRIES_MAX), None);
                    }
                },
                AppsAt::Apps(_, app @ Some(_)) => {
                    let Some(l) = app else { return Ok(None) };
                    match l.step(w) {
                        Ok(false) => return Ok(None),
                        Ok(true) => {}
                        // The card failed, or there is no memory: that is not about this app.
                        Err(AppReadErr::Card(SdError::Card)) => return Err(SdError::Card),
                        Err(AppReadErr::NoMemory) => return Err(SdError::Fs),
                        // A damaged folder shows as an app that has nothing to open.
                        Err(_) => (l.app.cfg, l.app.has_main) = (None, false),
                    }
                    return Ok(app.take().map(|l| l.app));
                }
                AppsAt::Apps(scan, app) => match scan.next(w)? {
                    Look::Entry(e) => {
                        if let Some(folder) = app_folder(&e) {
                            *app = Some(Listing::new(folder, e.cluster(w.geom())));
                        }
                    }
                    Look::End => self.at = AppsAt::Done,
                    Look::TooMany => {
                        self.more = true;
                        self.at = AppsAt::Done;
                    }
                    Look::Pause => return Ok(None),
                },
                AppsAt::Done => return Ok(None),
            }
        }
    }
}

/// One app's `APP.CFG` and sources on their way into memory ([`SdStore::app_begin`]).
#[derive(Debug)]
pub struct AppCursor {
    folder: [u8; 8],
    at: AppAt,
    files: Vec<Loading>,
}

#[derive(Debug)]
enum AppAt {
    Way(Way),
    /// The scan, the sources so far, and the bytes in all files so far.
    List(Counted, u8, u32),
    /// The file being read.
    Read(usize),
    Done,
    Failed(AppReadErr),
}

impl AppCursor {
    /// Goes on; whether there is more to do.
    fn step<D: BlockDevice>(&mut self, w: &mut Walk<'_, D>) -> Result<bool, AppReadErr> {
        match &mut self.at {
            AppAt::Way(way) => {
                if let Some(c) = way.step(w, &self.folder)? {
                    self.at = AppAt::List(Counted::new(c, APP_ENTRIES_MAX), 0, 0);
                }
                Ok(true)
            }
            AppAt::List(scan, lua, bytes) => loop {
                match scan.next(w)? {
                    Look::Entry(e) if is_code(&e) => {
                        if e.name() != CFG {
                            if *lua == LUA_FILES_MAX {
                                return Err(AppReadErr::TooMany);
                            }
                            *lua += 1;
                        }
                        *bytes = bytes
                            .checked_add(e.size())
                            .filter(|&b| b <= CODE_MAX)
                            .ok_or(AppReadErr::TooBig)?;
                        self.files
                            .try_reserve(1)
                            .map_err(|_| AppReadErr::NoMemory)?;
                        self.files.push(Loading::new(e, w.geom()));
                    }
                    Look::Entry(_) => {}
                    Look::End => {
                        self.files.iter_mut().try_for_each(Loading::reserve)?;
                        self.at = AppAt::Read(0);
                        return Ok(true);
                    }
                    Look::TooMany => return Err(AppReadErr::TooMany),
                    Look::Pause => return Ok(true),
                }
            },
            AppAt::Read(i) => {
                let Some(f) = self.files.get_mut(*i) else {
                    self.at = AppAt::Done;
                    return Ok(false);
                };
                if f.step(w)? {
                    *i += 1;
                }
                Ok(true)
            }
            AppAt::Done => Ok(false),
            AppAt::Failed(e) => Err(*e),
        }
    }
}

/// A place in an asset ([`SdStore::asset_begin`]). Kept for the next read, it saves the search, and
/// reading on from there follows no chain again.
#[derive(Debug)]
pub struct AssetCursor {
    folder: [u8; 8],
    name: [u8; 11],
    at: AssetAt,
}

#[derive(Debug)]
enum AssetAt {
    Way(Way),
    Find(Counted),
    Open(Entry, ChainPos),
    Failed(AppReadErr),
}

impl AssetCursor {
    fn step<D: BlockDevice>(
        &mut self,
        w: &mut Walk<'_, D>,
        offset: u32,
        out: &mut [u8],
    ) -> Result<Option<usize>, AppReadErr> {
        match &mut self.at {
            AssetAt::Way(way) => {
                if let Some(c) = way.step(w, &self.folder)? {
                    self.at = AssetAt::Find(Counted::new(c, APP_ENTRIES_MAX));
                }
                Ok(None)
            }
            AssetAt::Find(scan) => loop {
                match scan.next(w)? {
                    Look::Entry(e) if e.name() == self.name && e.is_file() && e.is_shown() => {
                        if e.size() > ASSET_MAX {
                            return Err(AppReadErr::TooBig);
                        }
                        self.at = AssetAt::Open(e, ChainPos::new(e.cluster(w.geom())));
                        return Ok(None);
                    }
                    Look::Entry(_) => {}
                    Look::End => return Err(AppReadErr::NotFound),
                    Look::TooMany => return Err(AppReadErr::TooMany),
                    Look::Pause => return Ok(None),
                }
            },
            AssetAt::Open(e, pos) => {
                let left = e.size().saturating_sub(offset) as usize;
                let want = left.min(out.len()).min(READ_STEP);
                if want == 0 {
                    return Ok(Some(0));
                }
                if w.entry_block(e)?.is_none() {
                    return Err(AppReadErr::Changed);
                }
                let mut n = 0;
                for _ in 0..FILE_STEP {
                    if n == want {
                        break;
                    }
                    let at = offset as usize + n;
                    let Some(block) = pos.seek(w, (at / BLOCK) as u32)? else {
                        break;
                    };
                    let b = w.read(block)?;
                    let part = &b[at % BLOCK..];
                    let len = part.len().min(want - n);
                    out[n..n + len].copy_from_slice(&part[..len]);
                    n += len;
                }
                Ok((n > 0).then_some(n))
            }
            AssetAt::Failed(e) => Err(*e),
        }
    }
}

impl<D: BlockDevice, R: CryptoRng> SdStore<D, R> {
    /// Starts a walk over the app folders. Reads nothing yet.
    pub fn apps_begin(&self) -> AppsCursor {
        AppsCursor {
            at: AppsAt::Root(DirScan::root(&self.io.geom, DIR_BLOCKS_MAX)),
            more: false,
        }
    }

    /// Goes on with the walk; hands at most one app to `f`. `Ok(true)`: there is more to do. A card
    /// without `APPS` has no apps, which is no error. An app whose folder is damaged is given without
    /// `cfg` and `has_main`.
    ///
    /// # Errors
    ///
    /// [`SdError`]; the walk is over then.
    pub fn apps_step(
        &mut self,
        c: &mut AppsCursor,
        f: &mut dyn FnMut(DirApp),
    ) -> Result<bool, SdError> {
        match self.io.walk(|w| c.step(w)) {
            Ok(app) => {
                if let Some(app) = app {
                    f(app);
                }
                Ok(!matches!(c.at, AppsAt::Done))
            }
            Err(e) => {
                c.at = AppsAt::Done;
                Err(e)
            }
        }
    }

    /// Starts reading the app in `folder` (NUL padded). Reads nothing yet.
    ///
    /// # Errors
    ///
    /// [`AppReadErr::NotFound`] when `folder` is not a name an app can have. That there is no such
    /// folder shows in [`SdStore::app_step`].
    pub fn app_begin(&mut self, folder: [u8; 8]) -> Result<AppCursor, AppReadErr> {
        id_base(&folder).ok_or(AppReadErr::NotFound)?;
        Ok(AppCursor {
            folder,
            at: AppAt::Way(Way::new(&self.io.geom)),
            files: Vec::new(),
        })
    }

    /// Reads on. `Ok(true)`: there is more to do. All limits are checked before memory is taken, and
    /// running out of memory is an error, never a panic.
    ///
    /// # Errors
    ///
    /// See [`AppReadErr`]; the reading is over then.
    pub fn app_step(&mut self, c: &mut AppCursor) -> Result<bool, AppReadErr> {
        let r = self
            .io
            .walk(|w| Ok(c.step(w)))
            .unwrap_or_else(|e| Err(e.into()));
        if let Err(e) = r {
            c.at = AppAt::Failed(e);
            c.files = Vec::new();
        }
        r
    }

    /// The files, once [`SdStore::app_step`] has returned `Ok(false)` (none before that): names as in the directory
    /// (`MAIN.LUA`), NUL padded. Two files can have one name on a crafted card: the caller refuses
    /// that.
    pub fn app_finish(c: AppCursor) -> Vec<([u8; 12], Vec<u8>)> {
        if !matches!(c.at, AppAt::Done) {
            return Vec::new();
        }
        c.files
            .into_iter()
            .map(|f| (file_name(&f.entry.name()), f.data))
            .collect()
    }

    /// Starts reading the asset `name` (uppercase, `TILES.BIN`) of the app in `folder`. Reads nothing
    /// yet.
    ///
    /// # Errors
    ///
    /// [`AppReadErr::NotFound`] when a name is not allowed.
    pub fn asset_begin(&mut self, folder: [u8; 8], name: &[u8]) -> Result<AssetCursor, AppReadErr> {
        id_base(&folder).ok_or(AppReadErr::NotFound)?;
        Ok(AssetCursor {
            folder,
            name: asset_name(name).ok_or(AppReadErr::NotFound)?,
            at: AssetAt::Way(Way::new(&self.io.geom)),
        })
    }

    /// Goes towards `offset` and fills `out` from there, at most [`READ_STEP`] bytes of it. The bytes
    /// read, 0 at or past the end; `None`: there is more to do, call it again with the same `offset`.
    /// Fewer bytes than asked for do not mean the end: a step reads at most 8 blocks, and may use up
    /// its links before that.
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
        let r = self
            .io
            .walk(|w| Ok(c.step(w, offset, out)))
            .unwrap_or_else(|e| Err(e.into()));
        if let Err(e) = r {
            c.at = AssetAt::Failed(e);
        }
        r
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_and_asset_names() {
        for good in [&b"A\0\0\0\0\0\0\0"[..], b"SNAKE_-2", b"0\0\0\0\0\0\0\0"] {
            assert!(id_base(good.try_into().unwrap()).is_some(), "{good:?}");
        }
        for bad in [
            &b"\0\0\0\0\0\0\0\0"[..],
            b"_A\0\0\0\0\0\0",
            b"-A\0\0\0\0\0\0",
            b"snake\0\0\0",
            b"A\0B\0\0\0\0\0",
            b"A B\0\0\0\0\0",
            b"A.B\0\0\0\0\0",
            b"..\0\0\0\0\0\0",
            b"A/B\0\0\0\0\0",
            b"\x80\0\0\0\0\0\0\0",
        ] {
            assert_eq!(id_base(bad.try_into().unwrap()), None, "{bad:?}");
        }
        assert_eq!(asset_name(b"TILES.BIN"), Some(*b"TILES   BIN"));
        assert_eq!(asset_name(b"README"), Some(*b"README     "));
        assert_eq!(asset_name(b"ABCDEFGH._-1"), Some(*b"ABCDEFGH_-1"));
        for bad in [
            &b""[..],
            b".",
            b"..",
            b".BIN",
            b"A.",
            b"A.BINS",
            b"A.B.C",
            b"ABCDEFGHI",
            b"a.bin",
            b"A/B",
            b"APP.CFG",
            b"MAIN.LUA",
            b"X.LUA",
            b"TILES~1.BIN",
            b"A .BIN",
            b"\x80.BIN",
        ] {
            assert_eq!(asset_name(bad), None, "{bad:?}");
        }
    }
}
