//! Listing one folder of the card, in small steps, for the user to look at.
//!
//! Read-only: nothing on the card is changed, and no file is opened. The names are the 8.3 short
//! names, as the rest of the crate uses them; parts of long names, `.`, `..` and volume labels are
//! passed over, and everything else is listed, hidden and system entries included.
//!
//! The card is untrusted, and so is the cluster a caller asks for (it came from an earlier list,
//! maybe of another card): it is checked against the volume before anything is read. A folder
//! whose chain loops, or that never ends, stops at [`DIR_BLOCKS_MAX`] blocks or
//! [`BROWSE_ROWS_MAX`] rows. One step reads at most [`DIR_STEP`](crate::apps::DIR_STEP) directory
//! and [`LINKS_STEP`](crate::apps::LINKS_STEP) FAT blocks, as the steps of [`apps`](crate::apps)
//! do, and no directory stays open between two steps.

use alloc::vec::Vec;

use embedded_sdmmc::BlockDevice;
use rand_core::CryptoRng;

use crate::apps::DIR_BLOCKS_MAX;
use crate::fat::Geom;
use crate::small_sort::sort_by_key;
use crate::store::{SdError, SdStore};
use crate::walk::{DirScan, Entry, Next, Walk};

/// The most rows of a folder that are kept.
pub const BROWSE_ROWS_MAX: usize = 200;

/// Which folder to list.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Folder {
    /// The card's root directory.
    Root,
    /// The folder that starts at this cluster (from a [`DirKind::Folder`]); any number is allowed.
    At(u32),
}

/// An entry of a folder.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct DirRow {
    /// The name with its dot (`NAME.EXT`), NUL padded: printable ASCII, anything else is `?`.
    pub name: [u8; 12],
    /// Folder or file.
    pub kind: DirKind,
    /// Marked as hidden or as a system entry.
    pub hidden: bool,
}

/// What an entry is.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum DirKind {
    /// A folder and its first cluster as the card says, unchecked: for [`Folder::At`].
    Folder(u32),
    /// A file.
    File {
        /// Its size, as the directory says.
        bytes: u32,
    },
}

/// A folder's entries.
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct DirList {
    /// Folders first, then by name. At most [`BROWSE_ROWS_MAX`], the first ones on the card.
    pub rows: Vec<DirRow>,
    /// There are more entries, or there was no memory for the rows.
    pub more: bool,
}

/// A list on its way ([`SdStore::browse_begin`]).
#[derive(Debug)]
pub struct BrowseCursor {
    scan: DirScan,
    list: DirList,
    /// The list was handed out, or there is no memory for one.
    done: bool,
}

/// The name for the list: base, dot, extension, without the padding.
fn shown_name(raw: &[u8; 11]) -> [u8; 12] {
    let (base, ext) = raw.split_at(8);
    let mut out = [0; 12];
    let dot: &[u8] = if ext.trim_ascii_end().is_empty() {
        b""
    } else {
        b"."
    };
    let text = [base.trim_ascii_end(), dot, ext.trim_ascii_end()];
    for (o, &c) in out.iter_mut().zip(text.into_iter().flatten()) {
        *o = if c == b' ' || c.is_ascii_graphic() {
            c
        } else {
            b'?'
        };
    }
    if out[0] == 0 {
        out[0] = b'?';
    }
    out
}

/// The row for `e`; `None` for what is not listed.
fn row(e: &Entry, g: &Geom) -> Option<DirRow> {
    let name = e.name();
    if name == *b".          " || name == *b"..         " {
        return None;
    }
    let kind = if e.is_dir() {
        DirKind::Folder(e.cluster(g))
    } else if e.is_file() {
        DirKind::File { bytes: e.size() }
    } else {
        // A volume label.
        return None;
    };
    Some(DirRow {
        name: shown_name(&name),
        kind,
        hidden: !e.is_shown(),
    })
}

impl BrowseCursor {
    /// Goes on; whether the list is complete.
    fn step<D: BlockDevice>(&mut self, w: &mut Walk<'_, D>) -> Result<bool, SdError> {
        while !self.done {
            match self.scan.next(w)? {
                Next::Entry(e) => {
                    let Some(r) = row(&e, w.geom()) else {
                        continue;
                    };
                    if self.list.rows.len() == BROWSE_ROWS_MAX {
                        self.list.more = true;
                        break;
                    }
                    // Within the memory reserved in `browse_begin`.
                    self.list.rows.push(r);
                }
                Next::End => break,
                Next::Limit => {
                    self.list.more = true;
                    break;
                }
                Next::Pause => return Ok(false),
            }
        }
        self.done = true;
        Ok(true)
    }
}

impl<D: BlockDevice, R: CryptoRng> SdStore<D, R> {
    /// Starts to list `folder`. Reads nothing yet, but takes the memory for all rows; without it
    /// the list is empty with [`DirList::more`] set.
    pub fn browse_begin(&self, folder: Folder) -> BrowseCursor {
        let mut list = DirList::default();
        list.more = list.rows.try_reserve_exact(BROWSE_ROWS_MAX).is_err();
        BrowseCursor {
            scan: match folder {
                Folder::Root => DirScan::root(&self.io.geom, DIR_BLOCKS_MAX),
                Folder::At(c) => DirScan::dir(c, DIR_BLOCKS_MAX),
            },
            done: list.more,
            list,
        }
    }

    /// Goes on with the list; `Some` once it is complete (a later call gives an empty one).
    ///
    /// # Errors
    ///
    /// [`SdError::Card`] when the card fails. [`SdError::Fs`] when the folder starts outside the
    /// volume or its chain breaks: the folder is damaged, which says nothing about the store.
    pub fn browse_step(&mut self, c: &mut BrowseCursor) -> Result<Option<DirList>, SdError> {
        if !self.io.walk(|w| c.step(w))? {
            return Ok(None);
        }
        let mut list = core::mem::take(&mut c.list);
        sort_by_key(&mut list.rows, |r| {
            (matches!(r.kind, DirKind::File { .. }), r.name)
        });
        Ok(Some(list))
    }
}
