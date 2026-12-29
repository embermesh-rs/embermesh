//! Bounded access to directories, files and the FAT, for work that is split into steps.
//!
//! embedded-sdmmc finds a file by walking its directory from the start, reaches an offset by
//! following the chain from the first cluster, and looks for a free cluster through the whole FAT.
//! Each of these can take minutes on a crafted or just a full card, in one call. A [`Walk`] is one
//! step with a budget instead: it stops when that is used up, and the places it was at
//! ([`DirScan`], [`ChainPos`], [`Search`]) let the next step go on from there.
//!
//! In one step, a walk reads at most [`DIR_STEP`] directory blocks and [`LINKS_STEP`] FAT blocks,
//! however the card's structures look. Changing a link or a directory entry reads one more block
//! each, and callers do that at most once a step; the file blocks they read or write are theirs to
//! count.
//!
//! Other parts of the store may change the card between two steps. So whoever keeps an [`Entry`]
//! checks it again ([`Walk::entry_block`]) before relying on it, and a free cluster or a free
//! directory entry is taken in the very step that saw it free.

use alloc::vec::Vec;

use embedded_sdmmc::{Block, BlockDevice};

use crate::apps::{DIR_STEP, LINKS_STEP};
use crate::fat::{self, END_MARK, Geom, Link, Root};
use crate::store::SdError;

/// Bytes in a directory entry.
const ENTRY: usize = 32;
/// Directory entries in a block.
const ENTRIES: u8 = 16;

const ATTR_HIDDEN: u8 = 0x02;
const ATTR_SYSTEM: u8 = 0x04;
const ATTR_VOLUME: u8 = 0x08;
const ATTR_DIR: u8 = 0x10;
const ATTR_ARCHIVE: u8 = 0x20;
/// A part of a long name.
const ATTR_LFN: u8 = 0x0F;

/// 2000-01-01, as [`FixedTime`](crate::FixedTime) gives it.
const FAT_DATE: u16 = (20 << 9) | (1 << 5) | 1;

/// One step on the card.
pub(crate) struct Walk<'a, D: BlockDevice> {
    dev: &'a D,
    g: Geom,
    /// Directory blocks this step may still read.
    dir_left: u32,
    /// FAT blocks this step may still read, or links it may still follow.
    links_left: u32,
    dir: Option<(u32, Block)>,
    /// A block of the first FAT, by its number in it.
    fat: Option<(u32, Block)>,
    /// Clusters taken from the free ones.
    pub taken: u32,
    /// Clusters given back.
    pub freed: u32,
}

/// A directory entry and where it is.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Entry {
    raw: [u8; ENTRY],
    block: u32,
    at: u16,
}

impl Entry {
    /// The name as on the card: 8 + 3 bytes, space padded.
    pub(crate) fn name(&self) -> [u8; 11] {
        let mut n = [0; 11];
        n.copy_from_slice(&self.raw[..11]);
        n
    }

    /// A folder, hidden or not.
    pub(crate) fn is_dir(&self) -> bool {
        self.raw[11] & (ATTR_DIR | ATTR_VOLUME) == ATTR_DIR
    }

    /// A file, hidden or not.
    pub(crate) fn is_file(&self) -> bool {
        self.raw[11] & (ATTR_DIR | ATTR_VOLUME) == 0
    }

    /// Neither hidden nor a system entry.
    pub(crate) fn is_shown(&self) -> bool {
        self.raw[11] & (ATTR_HIDDEN | ATTR_SYSTEM) == 0
    }

    /// The size, as the directory says.
    pub(crate) fn size(&self) -> u32 {
        u32::from_le_bytes([self.raw[28], self.raw[29], self.raw[30], self.raw[31]])
    }

    /// The first cluster, unchecked; 0 for none.
    pub(crate) fn cluster(&self, g: &Geom) -> u32 {
        g.entry_cluster(&self.raw)
    }

    fn range(&self) -> core::ops::Range<usize> {
        let at = usize::from(self.at);
        at..at + ENTRY
    }
}

/// A place in a directory.
#[derive(Clone, Copy, Debug)]
pub(crate) struct DirScan {
    root: Option<(u32, u32)>,
    /// The cluster; without meaning in a FAT16 root directory (`root`).
    cluster: u32,
    /// The block in the cluster, or in the FAT16 root directory.
    blk: u32,
    /// The next entry in the block.
    entry: u8,
    /// The block was counted in `left`.
    counted: bool,
    /// Blocks that may still be looked at.
    left: u32,
    done: bool,
    /// The first unused entry seen: its block and offset.
    free: Option<(u32, u16)>,
}

/// What [`DirScan::next`] came to.
#[derive(Debug)]
pub(crate) enum Next {
    /// An entry in use, which is no part of a long name.
    Entry(Entry),
    /// The end of the directory.
    End,
    /// The directory goes on after the most blocks to look at.
    Limit,
    /// The step's budget is used up.
    Pause,
}

impl DirScan {
    /// From the start of the root directory, over at most `blocks` blocks.
    pub(crate) fn root(g: &Geom, blocks: u32) -> Self {
        match g.root {
            Root::Fixed { start, blocks: n } => Self::new(Some((start, n)), 0, blocks),
            Root::Chain(c) => Self::new(None, c, blocks),
        }
    }

    /// From the start of the directory at `cluster`, over at most `blocks` blocks.
    pub(crate) fn dir(cluster: u32, blocks: u32) -> Self {
        Self::new(None, cluster, blocks)
    }

    fn new(root: Option<(u32, u32)>, cluster: u32, left: u32) -> Self {
        Self {
            root,
            cluster,
            blk: 0,
            entry: 0,
            counted: false,
            left,
            done: false,
            free: None,
        }
    }

    /// The first unused entry passed so far.
    pub(crate) fn free(&self) -> Option<(u32, u16)> {
        self.free
    }

    /// The cluster the scan is in: the directory's last one after [`Next::End`] without an unused
    /// entry.
    pub(crate) fn cluster(&self) -> u32 {
        self.cluster
    }

    /// The next entry.
    pub(crate) fn next<D: BlockDevice>(&mut self, w: &mut Walk<'_, D>) -> Result<Next, SdError> {
        while !self.done {
            if self.entry == ENTRIES {
                self.entry = 0;
                self.blk += 1;
                self.counted = false;
            }
            let (start, blocks) = match self.root {
                Some(r) => r,
                None => (
                    w.g.cluster_block(self.cluster).ok_or(SdError::Fs)?,
                    w.g.blocks_per_cluster,
                ),
            };
            if self.blk >= blocks {
                if self.root.is_some() {
                    break;
                }
                match w.follow(self.cluster)? {
                    None => return Ok(Next::Pause),
                    Some(Link::Next(c)) => {
                        self.cluster = c;
                        self.blk = 0;
                    }
                    Some(Link::End) => break,
                    Some(Link::Free | Link::Bad) => return Err(SdError::Fs),
                }
                continue;
            }
            if !self.counted && self.left == 0 {
                return Ok(Next::Limit);
            }
            let block = start + self.blk;
            let Some(b) = w.dir_block(block)? else {
                return Ok(Next::Pause);
            };
            if !self.counted {
                self.counted = true;
                self.left -= 1;
            }
            let at = usize::from(self.entry) * ENTRY;
            self.entry += 1;
            let mut raw = [0; ENTRY];
            raw.copy_from_slice(&b[at..at + ENTRY]);
            let place = (block, at as u16);
            match raw[0] {
                0x00 => {
                    self.free.get_or_insert(place);
                    break;
                }
                0xE5 => {
                    self.free.get_or_insert(place);
                }
                _ if raw[11] & 0x3F == ATTR_LFN => {}
                _ => {
                    return Ok(Next::Entry(Entry {
                        raw,
                        block: place.0,
                        at: place.1,
                    }));
                }
            }
        }
        self.done = true;
        Ok(Next::End)
    }
}

/// A place in a file: a cluster of its chain.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ChainPos {
    first: u32,
    cluster: u32,
    /// The number of `cluster` in the chain, from 0.
    index: u32,
}

impl ChainPos {
    pub(crate) fn new(first: u32) -> Self {
        Self {
            first,
            cluster: first,
            index: 0,
        }
    }

    /// Goes towards block `block` of the file and returns where it is on the card, or `None` when
    /// the step's budget is used up before. A chain that ends too early or leaves the volume is
    /// [`SdError::Fs`].
    pub(crate) fn seek<D: BlockDevice>(
        &mut self,
        w: &mut Walk<'_, D>,
        block: u32,
    ) -> Result<Option<u32>, SdError> {
        let (index, blk) = (
            block / w.g.blocks_per_cluster,
            block % w.g.blocks_per_cluster,
        );
        if index < self.index {
            *self = Self::new(self.first);
        }
        while self.index < index {
            match w.follow(self.cluster)? {
                None => return Ok(None),
                Some(Link::Next(c)) => {
                    self.cluster = c;
                    self.index += 1;
                }
                Some(_) => return Err(SdError::Fs),
            }
        }
        let start = w.g.cluster_block(self.cluster).ok_or(SdError::Fs)?;
        Ok(Some(start + blk))
    }
}

/// A search for free clusters, a FAT block at a time, once around the FAT.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Search {
    at: u32,
    left: u32,
}

impl Search {
    /// Starts at block `from` of the FAT, or at its start if there is no such block.
    pub(crate) fn new(g: &Geom, from: u32) -> Self {
        let left = g.fat_blocks();
        Self {
            at: if from < left { from } else { 0 },
            left,
        }
    }

    /// The FAT block the search is at.
    pub(crate) fn at(&self) -> u32 {
        self.at
    }
}

impl<'a, D: BlockDevice> Walk<'a, D> {
    pub(crate) fn new(dev: &'a D, g: Geom) -> Self {
        Self {
            dev,
            g,
            dir_left: DIR_STEP,
            links_left: LINKS_STEP,
            dir: None,
            fat: None,
            taken: 0,
            freed: 0,
        }
    }

    pub(crate) fn geom(&self) -> &Geom {
        &self.g
    }

    /// Reads a block of a file.
    pub(crate) fn read(&self, block: u32) -> Result<Block, SdError> {
        fat::read(self.dev, block).map_err(|_| SdError::Card)
    }

    /// Writes a block of a file.
    pub(crate) fn write(&self, block: u32, data: &[u8; 512]) -> Result<(), SdError> {
        let mut b = Block::new();
        b.copy_from_slice(data);
        fat::write(self.dev, block, &b).map_err(|_| SdError::Card)
    }

    fn dir_block(&mut self, block: u32) -> Result<Option<&Block>, SdError> {
        if self.dir.as_ref().is_none_or(|(have, _)| *have != block) {
            if self.dir_left == 0 {
                return Ok(None);
            }
            self.dir_left -= 1;
            self.dir = Some((block, self.read(block)?));
        }
        Ok(self.dir.as_ref().map(|(_, b)| b))
    }

    fn load_fat(&mut self, blk: u32) -> Result<&mut Block, SdError> {
        let b = match self.fat.take() {
            Some((have, b)) if have == blk => b,
            _ => self.read(self.g.fat_block(blk))?,
        };
        Ok(&mut self.fat.insert((blk, b)).1)
    }

    fn flush_fat(&self) -> Result<(), SdError> {
        match &self.fat {
            Some((blk, b)) => fat::flush_fat(self.dev, &self.g, *blk, b).map_err(|_| SdError::Card),
            None => Ok(()),
        }
    }

    /// The FAT block and byte offset of the entry of `cluster`, which must be in the volume.
    fn locate(&self, cluster: u32) -> Option<(u32, usize)> {
        if !self.g.valid_cluster(cluster) {
            return None;
        }
        self.g.locate_in_fat(cluster)
    }

    /// What follows `cluster`; `None` when the step's budget is used up.
    pub(crate) fn follow(&mut self, cluster: u32) -> Result<Option<Link>, SdError> {
        if self.links_left == 0 {
            return Ok(None);
        }
        self.links_left -= 1;
        self.link(cluster).map(Some)
    }

    /// The link of `cluster`, whatever is left of the step's budget: for one that was just followed,
    /// whose FAT block is still here.
    pub(crate) fn link(&mut self, cluster: u32) -> Result<Link, SdError> {
        let (blk, at) = self.locate(cluster).ok_or(SdError::Fs)?;
        let g = self.g;
        let v = g.get(self.load_fat(blk)?, at);
        Ok(g.link(v))
    }

    /// Takes up to `want` free clusters from the next FAT block that has any, linked into a chain
    /// with an end mark, and adds them to `out`. `Ok(false)`: none found yet, go on in the next
    /// step. [`SdError::Full`]: there are none.
    ///
    /// Nothing refers to the new chain yet: a power cut before the caller links it only loses the
    /// clusters.
    pub(crate) fn claim(
        &mut self,
        s: &mut Search,
        want: usize,
        out: &mut Vec<u32>,
    ) -> Result<bool, SdError> {
        let g = self.g;
        let per = g.per_fat_block();
        while s.left > 0 {
            if self.links_left == 0 {
                return Ok(false);
            }
            self.links_left -= 1;
            let first = s.at * per;
            let old = out.len();
            let b = self.load_fat(s.at)?;
            // Backwards, so that each cluster's successor is known when its entry is written.
            let free = |b: &Block, i: u32| {
                g.valid_cluster(first + i) && g.get(b, (i * 512 / per) as usize) == 0
            };
            out.extend((0..per).filter(|&i| free(b, i)).take(want));
            if out.len() > old {
                let mut next = END_MARK;
                for i in out[old..].iter_mut().rev() {
                    g.set(b, (*i * 512 / per) as usize, next);
                    *i += first;
                    next = *i;
                }
                self.taken += (out.len() - old) as u32;
                self.flush_fat()?;
                return Ok(true);
            }
            s.at = (s.at + 1) % g.fat_blocks();
            s.left -= 1;
        }
        Err(SdError::Full)
    }

    /// Lets the chain that ends with `last` go on with `next`.
    pub(crate) fn set_link(&mut self, last: u32, next: u32) -> Result<(), SdError> {
        let (blk, at) = self.locate(last).ok_or(SdError::Fs)?;
        let g = self.g;
        let b = self.load_fat(blk)?;
        if g.link(g.get(b, at)) != Link::End {
            return Err(SdError::Fs);
        }
        g.set(b, at, next);
        self.flush_fat()
    }

    /// Frees the chain from `*at` on, as far as the step's budget goes; `None` in `*at` at its end.
    /// A chain that runs into a free cluster (a looped one does), a bad one or one with a link out
    /// of the volume ends before it: that one is not changed. `most` counts down the clusters that
    /// may still be freed; what the chain has after them stays taken.
    pub(crate) fn free_chain(
        &mut self,
        at: &mut Option<u32>,
        most: &mut u32,
    ) -> Result<(), SdError> {
        let g = self.g;
        let mut dirty: Option<u32> = None;
        while let Some(c) = *at {
            let place = self.locate(c).filter(|_| *most > 0);
            let Some((blk, pos)) = place else {
                *at = None;
                break;
            };
            if self.links_left == 0 {
                break;
            }
            self.links_left -= 1;
            if dirty.is_some_and(|d| d != blk) {
                self.flush_fat()?;
                dirty = None;
            }
            let b = self.load_fat(blk)?;
            let link = g.link(g.get(b, pos));
            if matches!(link, Link::Free | Link::Bad) {
                *at = None;
                break;
            }
            g.set(b, pos, 0);
            dirty = Some(blk);
            self.freed += 1;
            *most -= 1;
            *at = match link {
                Link::Next(n) => Some(n),
                _ => None,
            };
        }
        if dirty.is_some() {
            self.flush_fat()?;
        }
        Ok(())
    }

    /// The directory block of `e`, if the entry is still the same.
    pub(crate) fn entry_block(&self, e: &Entry) -> Result<Option<Block>, SdError> {
        let b = self.read(e.block)?;
        Ok((b[e.range()] == e.raw).then_some(b))
    }

    fn replace_entry(&self, e: &mut Entry, raw: [u8; ENTRY]) -> Result<(), SdError> {
        let mut b = self.entry_block(e)?.ok_or(SdError::Fs)?;
        b[e.range()].copy_from_slice(&raw);
        fat::write(self.dev, e.block, &b).map_err(|_| SdError::Card)?;
        e.raw = raw;
        Ok(())
    }

    /// Changes the first cluster and the size of `e`.
    pub(crate) fn update_entry(
        &self,
        e: &mut Entry,
        cluster: u32,
        size: u32,
    ) -> Result<(), SdError> {
        let mut raw = e.raw;
        self.g.set_entry_cluster(&mut raw, cluster);
        raw[28..].copy_from_slice(&size.to_le_bytes());
        raw[11] |= ATTR_ARCHIVE;
        self.replace_entry(e, raw)
    }

    /// Marks `e` as deleted. Its clusters stay taken: see [`free_chain`](Self::free_chain).
    pub(crate) fn delete_entry(&self, mut e: Entry) -> Result<(), SdError> {
        let mut raw = e.raw;
        raw[0] = 0xE5;
        self.replace_entry(&mut e, raw)
    }

    /// Puts a new, empty file into the unused directory entry at `place`; `None` when that is in
    /// use by now.
    pub(crate) fn create_entry(
        &self,
        place: (u32, u16),
        name: [u8; 11],
    ) -> Result<Option<Entry>, SdError> {
        let mut raw = [0; ENTRY];
        raw[..11].copy_from_slice(&name);
        raw[11] = ATTR_ARCHIVE;
        raw[16..18].copy_from_slice(&FAT_DATE.to_le_bytes());
        raw[24..26].copy_from_slice(&FAT_DATE.to_le_bytes());
        let e = Entry {
            raw,
            block: place.0,
            at: place.1,
        };
        let mut b = self.read(e.block)?;
        if !matches!(b[usize::from(e.at)], 0x00 | 0xE5) {
            return Ok(None);
        }
        b[e.range()].copy_from_slice(&raw);
        fat::write(self.dev, e.block, &b).map_err(|_| SdError::Card)?;
        Ok(Some(e))
    }
}
