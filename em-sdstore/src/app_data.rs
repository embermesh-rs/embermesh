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
//! - A file whose header is neither zero nor valid may be the newer one, so it counts as that.
//! - A file with a zero header is a save that was cut: the other one is given, and it is not `older`.
//!   A damaged directory entry that leads to a zero block looks the same.
//! - Without `.AP1`, an `.AP0` that is empty or has a zero header is a first save that was cut:
//!   nothing is saved.
//!
//! # Saving
//!
//! Into the file that was not loaded, the first time into `.AP0`: all the clusters it needs are taken,
//! then its header is zeroed and flushed, the blocks are written and flushed, then the header. A cut at
//! any point leaves the other file as it was. A save needs the [`DataSlot`] of a load that worked, so
//! after an error of the card or with damaged data there is nothing to save with.
//!
//! That an older pair of files was put back is not noticed.
//!
//! # Whose clusters
//!
//! A damaged directory entry or FAT can make a file of ours lead into another one, for example into the
//! journal. So a save writes over the clusters of the file, and a deletion frees them, only when the
//! first block has the magic and the id of the app. A save also leaves them alone when the header has
//! the generation of the file that was loaded: then both entries lead to that one. Otherwise the save
//! takes new clusters and the deletion removes only the directory entry; the old clusters stay taken
//! until the card is checked on a PC. A zero block is not enough, because the prepared part of a journal
//! segment is zero as well. The price: a save that was cut after its header was zeroed, or a first one
//! that was cut, costs the clusters of one file.
//!
//! What this cannot see is a link damaged further on in the chain: only decryption could tell a block
//! of ours, and not one left over from a longer table. So a chain that starts well and then leads into
//! another file can still damage that: a save writes over at most 139 blocks of it, and a deletion frees
//! at most the clusters that the largest file takes (140 blocks).
//!
//! # Steps
//!
//! Every step reads and writes at most [`DATA_STEP`] blocks of files or of a directory, and follows at
//! most [`LINKS_STEP`](crate::apps::LINKS_STEP) links of a chain or reads that many blocks of
//! the FAT. On top of that come the blocks that hold the file's directory entry and one link: a step
//! reads at most 17 blocks.
//!
//! Other work on the store may run between two steps of a load, a save or a deletion. Two of these for
//! the same app must not run at the same time.

use alloc::vec::Vec;
use core::fmt;

use embedded_sdmmc::BlockDevice;
use rand_core::CryptoRng;
use zeroize::Zeroizing;

use crate::apps::id_base;
use crate::crypto::{self, AppSave, BLOCK, Key, Opened, PAYLOAD, app_ad};
use crate::fat::{Geom, Link};
use crate::keys;
use crate::store::{SdError, SdStore};
use crate::walk::{ChainPos, DirScan, Entry, Next, Search, Walk};

/// The largest table, bytes.
pub const MAX: usize = 65_536;
/// The most blocks read or written in one step.
pub const DATA_STEP: u32 = 8;

/// The most blocks of the identity folder that are searched, 8 in a step: room for 8192 files, twice
/// the most journal segments a manifest lists.
const FOLDER_BLOCKS_MAX: u32 = 512;
const MAGIC: &[u8; 8] = b"EMAPD1\0\0";

/// Where the next save of an app's data goes: the app, the file, and the generation, which follows an
/// authenticated one. Only a load that worked or a finished save gives one.
///
/// It is good only for the open store it came from, and only until the app's data is deleted. Never
/// carry it across a reopening of the store or a deletion: load again first. The files may be other ones
/// by then, and a save would go into the wrong one or with a wrong generation.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct DataSlot {
    id: [u8; 8],
    /// 0 for `.AP0`, 1 for `.AP1`.
    file: u8,
    /// The generation the next save gets.
    generation: u64,
}

/// What an app has saved.
pub enum Loaded {
    /// Nothing.
    None(DataSlot),
    /// This table.
    Data {
        /// The table.
        table: Zeroizing<Vec<u8>>,
        /// The other file is damaged and may have been the newer one. Mostly this table is an older
        /// one then. But when it is the header that is damaged, nothing says which file was newer: the
        /// flag is also set when the newest table was loaded and only the older file is broken.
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

/// Sealed blocks of a table of `len` bytes.
fn blocks_for(len: u32) -> u32 {
    len.div_ceil(PAYLOAD as u32).max(1)
}

/// The short names of the two files of the app `id`.
fn names(id: &[u8; 8]) -> Option<[[u8; 11]; 2]> {
    let base = id_base(id)?;
    let name = |ext: &[u8; 3]| {
        let mut n = [0; 11];
        n[..8].copy_from_slice(&base);
        n[8..].copy_from_slice(ext);
        n
    };
    Some([name(b"AP0"), name(b"AP1")])
}

fn header(s: &AppSave) -> [u8; BLOCK] {
    let mut h = [0; BLOCK];
    h[..8].copy_from_slice(MAGIC);
    h[8..16].copy_from_slice(&s.id);
    h[16..24].copy_from_slice(&s.generation.to_le_bytes());
    h[24..28].copy_from_slice(&s.len.to_le_bytes());
    h[28..44].copy_from_slice(&s.save_id);
    h
}

/// The generation in the header of the file `e`, if the first block has the magic and this `id`: only
/// then are its clusters taken for the app's own.
fn own_generation<D: BlockDevice>(
    w: &Walk<'_, D>,
    e: &Entry,
    id: &[u8; 8],
) -> Result<Option<u64>, SdError> {
    let Some(at) = w.geom().cluster_block(e.cluster(w.geom())) else {
        return Ok(None);
    };
    let b = w.read(at)?;
    let mut generation = [0; 8];
    generation.copy_from_slice(&b[16..24]);
    Ok((b[..8] == *MAGIC && b[8..16] == *id).then_some(u64::from_le_bytes(generation)))
}

/// What one of the two files looks like, from its size and its header, which nothing has
/// authenticated.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Head {
    Absent,
    /// Empty, or with a zero header: a save that was cut.
    Blank,
    /// Something else that is no file of this app.
    Bad,
    /// A header for this app, and a file large enough for it.
    Good(AppSave),
}

impl Head {
    fn parse(b: &[u8; BLOCK], id: &[u8; 8], size: u32) -> Self {
        if b.iter().all(|&x| x == 0) {
            return Self::Blank;
        }
        let mut generation = [0; 8];
        generation.copy_from_slice(&b[16..24]);
        let mut save_id = [0; 16];
        save_id.copy_from_slice(&b[28..44]);
        let len = u32::from_le_bytes([b[24], b[25], b[26], b[27]]);
        if b[..8] != *MAGIC
            || b[8..16] != *id
            || len as usize > MAX
            || size / BLOCK as u32 <= blocks_for(len)
        {
            return Self::Bad;
        }
        Self::Good(AppSave {
            id: *id,
            generation: u64::from_le_bytes(generation),
            len,
            save_id,
        })
    }

    fn read<D: BlockDevice>(
        w: &Walk<'_, D>,
        e: Option<&Entry>,
        id: &[u8; 8],
    ) -> Result<Self, SdError> {
        let Some(e) = e else {
            return Ok(Self::Absent);
        };
        if !e.is_file() {
            return Ok(Self::Bad);
        }
        if e.size() == 0 {
            return Ok(Self::Blank);
        }
        match w.geom().cluster_block(e.cluster(w.geom())) {
            Some(at) if e.size() >= BLOCK as u32 => Ok(Self::parse(&*w.read(at)?, id, e.size())),
            _ => Ok(Self::Bad),
        }
    }
}

/// Finding the two files of an app and reading their headers.
#[derive(Clone, Copy, Debug)]
struct Lookup {
    id: [u8; 8],
    /// `None`: the id is none, and there is nothing to look for.
    names: Option<[[u8; 11]; 2]>,
    dir: u32,
    scan: DirScan,
    scanned: bool,
    files: [Option<Entry>; 2],
    heads: [Head; 2],
}

impl Lookup {
    fn new(id: [u8; 8], dir: u32) -> Self {
        Self {
            id,
            names: names(&id),
            dir,
            scan: DirScan::dir(dir, FOLDER_BLOCKS_MAX),
            scanned: false,
            files: [None; 2],
            heads: [Head::Absent; 2],
        }
    }

    /// Goes on; whether `files` and `heads` are complete.
    fn step<D: BlockDevice>(&mut self, w: &mut Walk<'_, D>) -> Result<bool, SdError> {
        let names = self.names.ok_or(SdError::Fs)?;
        if self.scanned {
            for (h, e) in self.heads.iter_mut().zip(&self.files) {
                *h = Head::read(w, e.as_ref(), &self.id)?;
            }
            return Ok(true);
        }
        while self.files.iter().any(Option::is_none) {
            match self.scan.next(w)? {
                Next::Entry(e) if e.is_file() || e.is_dir() => {
                    if let Some(i) = names.iter().position(|n| *n == e.name()) {
                        // Of two entries with one name, the first counts, as in embedded-sdmmc.
                        self.files[i].get_or_insert(e);
                    }
                }
                Next::Entry(_) => {}
                Next::End => break,
                // Not everything was seen: that there is nothing cannot be said.
                Next::Limit => return Err(SdError::Fs),
                Next::Pause => return Ok(false),
            }
        }
        self.scanned = true;
        Ok(false)
    }

    /// Nothing was ever saved: no file, or only a first save that was cut.
    fn is_nothing(&self) -> bool {
        self.heads[1] == Head::Absent && matches!(self.heads[0], Head::Absent | Head::Blank)
    }
}

/// A load in progress ([`SdStore::app_data_load`]).
pub struct DataCursor {
    look: Lookup,
    key: Key,
    at: LoadAt,
}

enum LoadAt {
    Look,
    Read(Reading),
    Over(SdError),
}

struct Reading {
    file: u8,
    save: AppSave,
    pos: ChainPos,
    /// The next block, from 1.
    next: u32,
    table: Zeroizing<Vec<u8>>,
    /// The other file is newer, or may be, and is damaged.
    older: bool,
}

impl fmt::Debug for DataCursor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DataCursor").finish_non_exhaustive()
    }
}

impl DataCursor {
    fn step<D: BlockDevice>(&mut self, w: &mut Walk<'_, D>) -> Result<Option<Loaded>, SdError> {
        match &mut self.at {
            LoadAt::Look => {
                if !self.look.step(w)? {
                    return Ok(None);
                }
                if self.look.is_nothing() {
                    return Ok(Some(Loaded::None(DataSlot {
                        id: self.look.id,
                        file: 0,
                        generation: 1,
                    })));
                }
                self.pick(w.geom())
            }
            LoadAt::Read(r) => {
                match r.step(w, &self.key) {
                    Ok(false) => return Ok(None),
                    Ok(true) => {}
                    Err(SdError::Card) => return Err(SdError::Card),
                    // A block that does not authenticate, or a chain that does not reach it: this
                    // file is damaged. What is left of it is wiped before the other one is tried.
                    Err(_) => {
                        self.look.heads[usize::from(r.file)] = Head::Bad;
                        return self.pick(w.geom());
                    }
                }
                Ok(Some(Loaded::Data {
                    table: core::mem::take(&mut r.table),
                    older: r.older,
                    slot: DataSlot {
                        id: self.look.id,
                        file: 1 - r.file,
                        // From the generation the blocks have just authenticated.
                        generation: r.save.generation.checked_add(1).ok_or(SdError::Full)?,
                    },
                }))
            }
            LoadAt::Over(e) => Err(*e),
        }
    }

    /// Goes on with the file that says it is the newest of those not tried yet.
    fn pick(&mut self, g: &Geom) -> Result<Option<Loaded>, SdError> {
        let heads = &self.look.heads;
        let good = |i: u8| match heads[usize::from(i)] {
            Head::Good(s) => Some((i, s)),
            _ => None,
        };
        let newest = match (good(0), good(1)) {
            (Some(a), Some(b)) if b.1.generation > a.1.generation => Some(b),
            (a, b) => a.or(b),
        };
        let Some((file, save)) = newest else {
            return Ok(Some(Loaded::Damaged));
        };
        let first = self.look.files[usize::from(file)].map_or(0, |e| e.cluster(g));
        let mut table = Zeroizing::new(Vec::new());
        // `len` is at most MAX and fits the file. The exact size, so that no copy of the table is
        // left behind by growing. The crate has no error for this; none of this app's data is
        // touched then.
        table
            .try_reserve_exact(save.len as usize)
            .map_err(|_| SdError::Fs)?;
        self.at = LoadAt::Read(Reading {
            file,
            save,
            pos: ChainPos::new(first),
            next: 1,
            table,
            older: heads.contains(&Head::Bad),
        });
        Ok(None)
    }
}

impl Reading {
    /// Reads and opens blocks; whether the table is complete.
    fn step<D: BlockDevice>(&mut self, w: &mut Walk<'_, D>, key: &Key) -> Result<bool, SdError> {
        let n = blocks_for(self.save.len);
        for _ in 0..DATA_STEP {
            let Some(at) = self.pos.seek(w, self.next)? else {
                return Ok(false);
            };
            let ad = app_ad(&self.save, self.next, self.next == n);
            let Opened::Ok(pt) = crypto::open(key, &ad, &*w.read(at)?) else {
                return Err(SdError::Corrupt);
            };
            let left = self.save.len as usize - self.table.len();
            self.table.extend_from_slice(&pt[..left.min(PAYLOAD)]);
            if self.next == n {
                return Ok(true);
            }
            self.next += 1;
        }
        Ok(false)
    }
}

/// A save in progress ([`SdStore::app_data_save`]). Dropped before its end, it is a save that was cut,
/// which can leave clusters taken that no file has.
pub struct DataSave {
    name: [u8; 11],
    /// The slot of the save after this one.
    after: DataSlot,
    save: AppSave,
    key: Key,
    data: Zeroizing<Vec<u8>>,
    /// The first cluster of the identity folder.
    dir: u32,
    /// The clusters of the file, from the first, as far as they are known.
    chain: Vec<u32>,
    /// The chain is a new one, which the directory entry does not have yet.
    fresh: bool,
    at: SaveAt,
}

#[derive(Clone, Copy)]
enum SaveAt {
    /// Looks for the file, or for room for its directory entry.
    Find(DirScan),
    /// Looks for a cluster to make the folder larger, behind its last one.
    Grow(Search, u32),
    /// Zeroes that cluster from a block on.
    Blank {
        new: u32,
        blk: u32,
        last: u32,
    },
    /// Appends it to the folder.
    Join {
        new: u32,
        last: u32,
        /// Links that may still be followed: the folder may have become a loop.
        left: u32,
    },
    /// Looks whether the file's clusters are the app's own.
    Check(Entry),
    /// Follows the file's chain.
    Follow(Entry),
    /// Makes the chain longer.
    Extend(Entry, Search),
    /// Gives back the new clusters, from this one on: there are too few.
    Release(Option<u32>),
    /// Zeroes the file's header.
    Clear(Entry),
    /// Writes sealed blocks from this one on.
    Blocks(Entry, u32),
    /// Writes the size and the header.
    Commit(Entry),
    Done,
    Over(SdError),
}

impl fmt::Debug for DataSave {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DataSave")
            .field("bytes", &self.data.len())
            .finish_non_exhaustive()
    }
}

impl DataSave {
    /// Blocks in the file, with the header.
    fn blocks(&self) -> u32 {
        blocks_for(self.save.len) + 1
    }

    /// Clusters the file needs.
    fn clusters(&self, g: &Geom) -> usize {
        self.blocks().div_ceil(g.blocks_per_cluster) as usize
    }

    /// Where block `i` of the file is on the card.
    fn block(&self, g: &Geom, i: u32) -> Result<u32, SdError> {
        let c = self.chain.get((i / g.blocks_per_cluster) as usize);
        c.and_then(|&c| g.cluster_block(c))
            .map(|b| b + i % g.blocks_per_cluster)
            .ok_or(SdError::Fs)
    }

    /// What comes when the card has no room.
    fn no_room(&self) -> SaveAt {
        match self.chain.first() {
            Some(&c) if self.fresh => SaveAt::Release(Some(c)),
            _ => SaveAt::Over(SdError::Full),
        }
    }

    fn step<D: BlockDevice, R: CryptoRng>(
        &mut self,
        w: &mut Walk<'_, D>,
        rng: &mut R,
        alloc_at: &mut u32,
    ) -> Result<(), SdError> {
        let g = *w.geom();
        self.at = match self.at {
            SaveAt::Find(mut scan) => loop {
                match scan.next(w)? {
                    Next::Entry(e) if e.name() == self.name && e.is_file() => {
                        break SaveAt::Check(e);
                    }
                    Next::Entry(e) if e.name() == self.name && e.is_dir() => {
                        return Err(SdError::Fs);
                    }
                    Next::Entry(_) => {}
                    Next::Pause => break SaveAt::Find(scan),
                    Next::Limit => return Err(SdError::Fs),
                    Next::End => {
                        break match scan.free() {
                            Some(place) => match w.create_entry(place, self.name)? {
                                Some(e) => SaveAt::Follow(e),
                                // Another file has taken it since.
                                None => SaveAt::Find(DirScan::dir(self.dir, FOLDER_BLOCKS_MAX)),
                            },
                            None => SaveAt::Grow(Search::new(&g, *alloc_at), scan.cluster()),
                        };
                    }
                }
            },
            SaveAt::Grow(mut s, last) => {
                let mut new = Vec::new();
                let found = w.claim(&mut s, 1, &mut new)?;
                *alloc_at = s.at();
                match new.first() {
                    Some(&new) if found => SaveAt::Blank { new, blk: 0, last },
                    _ => SaveAt::Grow(s, last),
                }
            }
            SaveAt::Blank { new, mut blk, last } => {
                let start = g.cluster_block(new).ok_or(SdError::Fs)?;
                let to = g.blocks_per_cluster.min(blk + DATA_STEP);
                while blk < to {
                    w.write(start + blk, &[0; BLOCK])?;
                    blk += 1;
                }
                if blk == g.blocks_per_cluster {
                    SaveAt::Join {
                        new,
                        last,
                        left: FOLDER_BLOCKS_MAX,
                    }
                } else {
                    SaveAt::Blank { new, blk, last }
                }
            }
            SaveAt::Join {
                new,
                mut last,
                mut left,
            } => loop {
                // The folder may have grown since.
                match w.follow(last)? {
                    None => break SaveAt::Join { new, last, left },
                    Some(Link::Next(c)) => {
                        last = c;
                        left = left.checked_sub(1).ok_or(SdError::Fs)?;
                    }
                    Some(Link::End) => {
                        w.set_link(last, new)?;
                        break SaveAt::Find(DirScan::dir(self.dir, FOLDER_BLOCKS_MAX));
                    }
                    Some(Link::Free | Link::Bad) => return Err(SdError::Fs),
                }
            },
            SaveAt::Check(e) => {
                w.entry_block(&e)?.ok_or(SdError::Fs)?;
                let has = own_generation(w, &e, &self.save.id)?;
                // The generation before this one is that of the file that was loaded.
                if has.is_some_and(|n| n.checked_add(1) != Some(self.save.generation)) {
                    self.chain.push(e.cluster(&g));
                    self.fresh = false;
                }
                SaveAt::Follow(e)
            }
            SaveAt::Follow(e) => loop {
                let Some(&last) = self.chain.last() else {
                    break SaveAt::Extend(e, Search::new(&g, *alloc_at));
                };
                // The last cluster that is needed is looked at too: it may be marked bad.
                match w.follow(last)? {
                    None => break SaveAt::Follow(e),
                    Some(Link::Next(_) | Link::End) if self.chain.len() >= self.clusters(&g) => {
                        break SaveAt::Clear(e);
                    }
                    // In a looped chain, one block would overwrite another.
                    Some(Link::Next(c)) if !self.chain.contains(&c) => self.chain.push(c),
                    Some(Link::End) => break SaveAt::Extend(e, Search::new(&g, *alloc_at)),
                    // The chain is broken: nothing of it is used.
                    Some(_) => {
                        self.chain.clear();
                        self.fresh = true;
                    }
                }
            },
            SaveAt::Extend(e, mut s) => {
                w.entry_block(&e)?.ok_or(SdError::Fs)?;
                let old = self.chain.len();
                let want = self.clusters(&g) - old;
                let found = w.claim(&mut s, want, &mut self.chain);
                *alloc_at = s.at();
                match found {
                    Err(SdError::Full) => self.no_room(),
                    Err(e) => return Err(e),
                    Ok(false) => SaveAt::Extend(e, s),
                    Ok(true) => {
                        if let Some(last) = old.checked_sub(1) {
                            w.set_link(self.chain[last], self.chain[old])?;
                        }
                        if self.chain.len() < self.clusters(&g) {
                            SaveAt::Extend(e, s)
                        } else {
                            SaveAt::Clear(e)
                        }
                    }
                }
            }
            SaveAt::Release(mut at) => {
                // Only clusters of this save are in the chain.
                let mut most = self.chain.len() as u32;
                w.free_chain(&mut at, &mut most)?;
                match at {
                    Some(_) => SaveAt::Release(at),
                    None => SaveAt::Over(SdError::Full),
                }
            }
            SaveAt::Clear(mut e) => {
                w.entry_block(&e)?.ok_or(SdError::Fs)?;
                // A new cluster may hold an old header: it is zeroed before the entry shows it.
                w.write(self.block(&g, 0)?, &[0; BLOCK])?;
                if self.fresh {
                    w.update_entry(&mut e, self.chain[0], BLOCK as u32)?;
                }
                SaveAt::Blocks(e, 1)
            }
            SaveAt::Blocks(e, first) => {
                w.entry_block(&e)?.ok_or(SdError::Fs)?;
                let n = blocks_for(self.save.len);
                let to = n.min(first + DATA_STEP - 1);
                for i in first..=to {
                    let mut pt = Zeroizing::new([0u8; PAYLOAD]);
                    let from = (i as usize - 1) * PAYLOAD;
                    let part = &self.data[from..self.data.len().min(from + PAYLOAD)];
                    pt[..part.len()].copy_from_slice(part);
                    let b = crypto::seal(&self.key, rng, &app_ad(&self.save, i, i == n), &pt);
                    w.write(self.block(&g, i)?, &b)?;
                }
                if to == n {
                    SaveAt::Commit(e)
                } else {
                    SaveAt::Blocks(e, to + 1)
                }
            }
            SaveAt::Commit(mut e) => {
                let size = e.size().max(self.blocks() * BLOCK as u32);
                w.update_entry(&mut e, self.chain[0], size)?;
                w.write(self.block(&g, 0)?, &header(&self.save))?;
                SaveAt::Done
            }
            SaveAt::Done => SaveAt::Done,
            SaveAt::Over(e) => return Err(e),
        };
        Ok(())
    }
}

/// The size being looked up ([`SdStore::app_data_size`]).
#[derive(Debug)]
pub struct DataSize {
    look: Lookup,
}

/// A deletion in progress ([`SdStore::app_data_delete`]). Dropped before its end, it can leave
/// clusters taken that no file has.
#[derive(Debug)]
pub struct DataDelete {
    at: DeleteAt,
}

#[derive(Clone, Copy, Debug)]
enum DeleteAt {
    Look(Lookup),
    /// Frees the clusters of a deleted file, then looks again.
    Free {
        at: Option<u32>,
        /// Clusters that may still be freed.
        most: u32,
        again: Lookup,
    },
    Done,
    Over(SdError),
}

impl DataDelete {
    fn step<D: BlockDevice>(&mut self, w: &mut Walk<'_, D>) -> Result<bool, SdError> {
        match &mut self.at {
            DeleteAt::Look(look) => {
                if !look.step(w)? {
                    return Ok(true);
                }
                // The lower generation goes first. A file that is damaged may be the newest, so it
                // goes last: alone, it can only be reported as damaged.
                let rank = |i: usize| match look.heads[i] {
                    Head::Absent | Head::Blank => (0, 0),
                    Head::Good(s) => (1, s.generation),
                    Head::Bad => (2, 0),
                };
                let file = match look.files {
                    [Some(a), Some(b)] => Some(if rank(1) < rank(0) { b } else { a }),
                    [a, b] => a.or(b),
                };
                let Some(e) = file else {
                    self.at = DeleteAt::Done;
                    return Ok(false);
                };
                if !e.is_file() {
                    return Err(SdError::Fs);
                }
                let own = own_generation(w, &e, &look.id)?.is_some();
                w.delete_entry(e)?;
                let g = w.geom();
                self.at = DeleteAt::Free {
                    at: own.then(|| e.cluster(g)),
                    most: (blocks_for(MAX as u32) + 1).div_ceil(g.blocks_per_cluster),
                    again: Lookup::new(look.id, look.dir),
                };
                Ok(true)
            }
            DeleteAt::Free { at, most, again } => {
                w.free_chain(at, most)?;
                if at.is_none() {
                    self.at = DeleteAt::Look(*again);
                }
                Ok(true)
            }
            DeleteAt::Done => Ok(false),
            DeleteAt::Over(e) => Err(*e),
        }
    }
}

impl<D: BlockDevice, R: CryptoRng> SdStore<D, R> {
    /// Starts loading what the app `id` (NUL padded) has saved. Reads nothing yet.
    pub fn app_data_load(&mut self, id: [u8; 8]) -> DataCursor {
        DataCursor {
            look: Lookup::new(id, self.io.dir_first),
            key: keys::app_data_key(&self.dek, &id),
            at: LoadAt::Look,
        }
    }

    /// Reads on. `None`: there is more to do.
    ///
    /// # Errors
    ///
    /// [`SdError`] when the card fails. The app's data must not be saved in this session then.
    pub fn app_data_load_step(&mut self, c: &mut DataCursor) -> Result<Option<Loaded>, SdError> {
        let r = self.io.walk(|w| c.step(w));
        match &r {
            Ok(None) => {}
            // Only one answer: asking again is an error.
            Ok(Some(_)) => c.at = LoadAt::Over(SdError::Fs),
            Err(e) => c.at = LoadAt::Over(*e),
        }
        r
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
        self.writable()?;
        let len = u32::try_from(data.len())
            .ok()
            .filter(|&n| n as usize <= MAX)
            .ok_or(SdError::Full)?;
        let mut save_id = [0; 16];
        self.rng.fill_bytes(&mut save_id);
        let dir = self.io.dir_first;
        Ok(DataSave {
            name: names(&slot.id).ok_or(SdError::Fs)?[usize::from(slot.file & 1)],
            after: DataSlot {
                id: slot.id,
                file: 1 - (slot.file & 1),
                generation: slot.generation.checked_add(1).ok_or(SdError::Full)?,
            },
            save: AppSave {
                id: slot.id,
                generation: slot.generation,
                len,
                save_id,
            },
            key: keys::app_data_key(&self.dek, &slot.id),
            data,
            dir,
            chain: Vec::new(),
            fresh: true,
            at: SaveAt::Find(DirScan::dir(dir, FOLDER_BLOCKS_MAX)),
        })
    }

    /// Writes on. `None`: there is more to do; else the table is on the card, and the next save uses
    /// this slot.
    ///
    /// # Errors
    ///
    /// [`SdError`]; the save is over then, and what was saved before is still there.
    pub fn app_data_save_step(&mut self, s: &mut DataSave) -> Result<Option<DataSlot>, SdError> {
        // With a known count, a card without room is told without a search through its FAT.
        if let (SaveAt::Extend(..), Some(free)) = (&s.at, self.io.free)
            && free < (s.clusters(&self.io.geom) - s.chain.len()) as u64
        {
            s.at = s.no_room();
        }
        let mut alloc_at = self.io.alloc_at;
        let rng = &mut self.rng;
        let r = self.io.walk(|w| s.step(w, rng, &mut alloc_at));
        self.io.alloc_at = alloc_at;
        if let Err(e) = r {
            s.at = SaveAt::Over(e);
            return Err(e);
        }
        Ok(matches!(s.at, SaveAt::Done).then_some(s.after))
    }

    /// Starts looking up how much the app `id` has saved. Reads nothing yet.
    pub fn app_data_size(&mut self, id: [u8; 8]) -> DataSize {
        DataSize {
            look: Lookup::new(id, self.io.dir_first),
        }
    }

    /// Looks on. `None`: there is more to do; else the bytes of the newest table as its header says,
    /// which nothing has authenticated. 0 only when there is nothing: damaged data counts as at least
    /// one byte.
    ///
    /// # Errors
    ///
    /// [`SdError`].
    pub fn app_data_size_step(&mut self, s: &mut DataSize) -> Result<Option<u32>, SdError> {
        let look = &mut s.look;
        if !self.io.walk(|w| look.step(w))? {
            return Ok(None);
        }
        if look.is_nothing() {
            return Ok(Some(0));
        }
        let newest = look.heads.iter().filter_map(|h| match h {
            Head::Good(s) => Some((s.generation, s.len)),
            _ => None,
        });
        Ok(Some(newest.max().map_or(1, |(_, len)| len.max(1))))
    }

    /// Starts deleting all that the app `id` has saved, damaged or not. Deletes nothing yet. Every
    /// [`DataSlot`] of this app is of no more use: load again.
    ///
    /// # Errors
    ///
    /// [`SdError::RollbackPending`] while the store is read-only.
    pub fn app_data_delete(&mut self, id: [u8; 8]) -> Result<DataDelete, SdError> {
        self.writable()?;
        Ok(DataDelete {
            at: DeleteAt::Look(Lookup::new(id, self.io.dir_first)),
        })
    }

    /// Deletes on: the file with the lower generation first, so that a cut never brings older data
    /// back. `Ok(false)`: nothing is left. Nothing to delete is no error.
    ///
    /// # Errors
    ///
    /// [`SdError`]; something may be left then.
    pub fn app_data_delete_step(&mut self, d: &mut DataDelete) -> Result<bool, SdError> {
        let r = self.io.walk(|w| d.step(w));
        if let Err(e) = r {
            d.at = DeleteAt::Over(e);
        }
        r
    }
}
