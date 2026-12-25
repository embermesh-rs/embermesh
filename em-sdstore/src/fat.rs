//! Raw FAT helpers that embedded-sdmmc 0.10 lacks.
//!
//! - Deleting a file there only marks its directory entry; the cluster chain stays allocated,
//!   so every deleted snapshot or pruned segment would leak its space. [`free_chain`] frees it.
//! - It has no free-space query; [`count_free`] scans the FAT.
//! - It keeps a free-cluster count from the FSInfo sector and would write it back stale after
//!   [`free_chain`]; [`invalidate_fsinfo_count`] marks the count unknown before mounting, so it
//!   never tracks one and a PC recomputes it.
//!
//! All values come from an untrusted card: every field is range-checked and loops are bounded.
//!
//! Writes here bypass the one-block cache of embedded-sdmmc. That is safe because they only
//! touch FAT blocks right after `delete_entry_in_dir` (whose last access leaves a directory block
//! in the cache) and the FSInfo block before the volume is mounted.

use embedded_sdmmc::{Block, BlockDevice, BlockIdx};

use crate::meter::{Clock, Metered};
use crate::store::OpenError;

/// The volume layout, read from the MBR and the boot sector.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Geom {
    fat32: bool,
    /// Absolute block of the first FAT.
    fat_start: u32,
    /// Blocks per FAT.
    fat_size: u32,
    num_fats: u32,
    /// Data clusters (cluster numbers 2..cluster_count + 2).
    pub cluster_count: u32,
    pub blocks_per_cluster: u32,
    /// Absolute block of the FSInfo sector (FAT32).
    fsinfo: Option<u32>,
    /// Absolute block of cluster 2.
    data_start: u32,
    /// The root directory.
    pub root: Root,
}

/// Where the root directory is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Root {
    /// A run of blocks before the data area (FAT16).
    Fixed { start: u32, blocks: u32 },
    /// A cluster chain (FAT32).
    Chain(u32),
}

/// What the FAT says about a cluster.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Link {
    /// The chain goes on with this cluster, which is in the volume.
    Next(u32),
    /// The chain ends.
    End,
    /// The cluster is free.
    Free,
    /// Marked bad, or a link outside the volume.
    Bad,
}

/// The FAT entry of the last cluster of a chain ([`Geom::set`] cuts it to the size of an entry).
pub(crate) const END_MARK: u32 = 0x0FFF_FFFF;

/// Why the geometry could not be read.
#[derive(Debug)]
pub(crate) enum GeomError<E> {
    Device(E),
    /// Not an MBR card with a FAT16/FAT32 first partition this code understands.
    NotFat,
}

fn le16(b: &[u8; 512], at: usize) -> u32 {
    u32::from(u16::from_le_bytes([b[at], b[at + 1]]))
}

fn le32(b: &[u8; 512], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

pub(crate) fn read<D: BlockDevice>(dev: &D, idx: u32) -> Result<Block, D::Error> {
    let mut b = [Block::new()];
    dev.read(&mut b, BlockIdx(idx))?;
    let [b] = b;
    Ok(b)
}

pub(crate) fn write<D: BlockDevice>(dev: &D, idx: u32, b: &Block) -> Result<(), D::Error> {
    dev.write(core::slice::from_ref(b), BlockIdx(idx))
}

impl Geom {
    /// Bytes per cluster.
    pub(crate) fn cluster_bytes(&self) -> u64 {
        u64::from(self.blocks_per_cluster) * 512
    }

    /// Clusters a file of `len` bytes takes.
    pub(crate) fn clusters_for(&self, len: u64) -> u64 {
        len.div_ceil(self.cluster_bytes())
    }

    fn entry_bytes(&self) -> u32 {
        if self.fat32 { 4 } else { 2 }
    }

    /// The FAT block and byte offset of the entry of `cluster` (in `u64`: a FAT32 cluster
    /// number times 4 does not fit in `u32` from `0x4000_0000` on).
    fn locate(&self, cluster: u32) -> (u64, usize) {
        let off = u64::from(cluster) * u64::from(self.entry_bytes());
        (off / 512, (off % 512) as usize)
    }

    /// The FAT block of the entry of `cluster` if it is inside the FAT, and the byte offset.
    pub(crate) fn locate_in_fat(&self, cluster: u32) -> Option<(u32, usize)> {
        let (blk, at) = self.locate(cluster);
        u32::try_from(blk)
            .ok()
            .filter(|&b| b < self.fat_size)
            .map(|b| (b, at))
    }

    pub(crate) fn get(&self, b: &Block, at: usize) -> u32 {
        if self.fat32 {
            le32(b, at) & 0x0FFF_FFFF
        } else {
            le16(b, at)
        }
    }

    pub(crate) fn set(&self, b: &mut Block, at: usize, v: u32) {
        let v = v.to_le_bytes();
        if self.fat32 {
            // The top 4 bits are reserved and kept.
            b[at + 3] = (b[at + 3] & 0xF0) | (v[3] & 0x0F);
            b[at..at + 3].copy_from_slice(&v[..3]);
        } else {
            b[at..at + 2].copy_from_slice(&v[..2]);
        }
    }

    pub(crate) fn valid_cluster(&self, c: u32) -> bool {
        c >= 2 && c - 2 < self.cluster_count
    }

    /// The meaning of the FAT entry `v`: 28 bits on FAT32, 16 on FAT16. The mark of a bad cluster
    /// is the one below the end marks, and is no cluster of any volume.
    pub(crate) fn link(&self, v: u32) -> Link {
        let end = if self.fat32 { 0x0FFF_FFF8 } else { 0xFFF8 };
        match v {
            0 => Link::Free,
            // As in embedded-sdmmc: 1 ends a chain on FAT32, and is no valid link on FAT16.
            1 if self.fat32 => Link::End,
            v if v >= end => Link::End,
            v if self.valid_cluster(v) => Link::Next(v),
            _ => Link::Bad,
        }
    }

    /// The absolute block where cluster `c` starts; `None` for one outside the volume.
    pub(crate) fn cluster_block(&self, c: u32) -> Option<u32> {
        if !self.valid_cluster(c) {
            return None;
        }
        (c - 2)
            .checked_mul(self.blocks_per_cluster)?
            .checked_add(self.data_start)
    }

    /// Entries in one FAT block.
    pub(crate) fn per_fat_block(&self) -> u32 {
        512 / self.entry_bytes()
    }

    /// The FAT blocks that hold the entries of the volume's clusters.
    pub(crate) fn fat_blocks(&self) -> u32 {
        (self.cluster_count + 2).div_ceil(self.per_fat_block())
    }

    /// The absolute block of block `blk` of the first FAT.
    pub(crate) fn fat_block(&self, blk: u32) -> u32 {
        self.fat_start + blk
    }

    /// The first cluster in the 32-byte directory entry `e`.
    pub(crate) fn entry_cluster(&self, e: &[u8; 32]) -> u32 {
        let lo = u32::from(u16::from_le_bytes([e[26], e[27]]));
        let hi = u32::from(u16::from_le_bytes([e[20], e[21]]));
        if self.fat32 { (hi << 16) | lo } else { lo }
    }

    /// Puts the first cluster `c` into the 32-byte directory entry `e`.
    pub(crate) fn set_entry_cluster(&self, e: &mut [u8; 32], c: u32) {
        let c = c.to_le_bytes();
        e[26..28].copy_from_slice(&c[..2]);
        if self.fat32 {
            e[20..22].copy_from_slice(&c[2..]);
        }
    }
}

/// The highest cluster count a FAT32 volume can have (entry values above are reserved).
const FAT32_MAX_CLUSTERS: u32 = 0x0FFF_FFF5;

/// Reads the layout of partition 1 (the one embedded-sdmmc mounts). Refuses a layout the card
/// cannot hold: a volume past the card's last block (`BlockDevice::num_blocks`, from the card's
/// CSD on [`SdCard`](crate::SdCard)), a FAT32 cluster count above `0x0FFF_FFF5` and a FAT32 root
/// directory cluster outside the volume. Also refused are two FAT32 layouts that embedded-sdmmc
/// reads in another way: with entries for a fixed root directory, after which the data would start
/// elsewhere, and with a FAT other than the first as the only one in use.
pub(crate) fn read_geom<D: BlockDevice>(dev: &D) -> Result<Geom, GeomError<D::Error>> {
    let card_blocks = dev.num_blocks().map_err(GeomError::Device)?.0;
    let mbr = read(dev, 0).map_err(GeomError::Device)?;
    if mbr[510] != 0x55 || mbr[511] != 0xAA {
        return Err(GeomError::NotFat);
    }
    let part = &mbr[446..462];
    if !matches!(part[4], 0x04 | 0x06 | 0x0B | 0x0C | 0x0E) {
        return Err(GeomError::NotFat);
    }
    let start = le32(&mbr, 446 + 8);
    // Not an error of the card, as which a read past its end would count.
    if start >= card_blocks {
        return Err(GeomError::NotFat);
    }
    let bpb = read(dev, start).map_err(GeomError::Device)?;
    let bytes_per_sector = le16(&bpb, 11);
    let spc = u32::from(bpb[13]);
    let reserved = le16(&bpb, 14);
    let num_fats = u32::from(bpb[16]);
    let root_entries = le16(&bpb, 17);
    let total = match le16(&bpb, 19) {
        0 => le32(&bpb, 32),
        t => t,
    };
    let fat_size = match le16(&bpb, 22) {
        0 => le32(&bpb, 36),
        f => f,
    };
    if bytes_per_sector != 512
        || spc == 0
        || !spc.is_power_of_two()
        || num_fats == 0
        || fat_size == 0
    {
        return Err(GeomError::NotFat);
    }
    let root_blocks = (root_entries * 32).div_ceil(512);
    let meta = num_fats
        .checked_mul(fat_size)
        .and_then(|f| f.checked_add(reserved))
        .and_then(|f| f.checked_add(root_blocks))
        .ok_or(GeomError::NotFat)?;
    let data = total.checked_sub(meta).ok_or(GeomError::NotFat)?;
    let end = start.checked_add(total).ok_or(GeomError::NotFat)?;
    if end > card_blocks {
        return Err(GeomError::NotFat);
    }
    let cluster_count = data / spc;
    let fat32 = if !(4085..=FAT32_MAX_CLUSTERS).contains(&cluster_count) {
        return Err(GeomError::NotFat);
    } else {
        cluster_count >= 65525
    };
    // No overflow: both are sums of parts of `total`, and `start + total` fits.
    let root_start = start + meta - root_blocks;
    let root = if fat32 {
        // Bit 7: the FATs are not copies of each other, and bits 0 to 3 say which one counts.
        let flags = le16(&bpb, 40);
        if root_entries != 0 || (flags & 0x80 != 0 && flags & 0x0F != 0) {
            return Err(GeomError::NotFat);
        }
        let root = le32(&bpb, 44);
        if root < 2 || root - 2 >= cluster_count {
            return Err(GeomError::NotFat);
        }
        Root::Chain(root)
    } else {
        Root::Fixed {
            start: root_start,
            blocks: root_blocks,
        }
    };
    // The FAT must hold an entry for every cluster.
    let entry = if fat32 { 4u64 } else { 2 };
    if (u64::from(cluster_count) + 2) * entry > u64::from(fat_size) * 512 {
        return Err(GeomError::NotFat);
    }
    let fat_start = start.checked_add(reserved).ok_or(GeomError::NotFat)?;
    let fsinfo = if fat32 {
        match le16(&bpb, 48) {
            0 | 0xFFFF => None,
            s if s < reserved => Some(start + s),
            _ => None,
        }
    } else {
        None
    };
    Ok(Geom {
        fat32,
        fat_start,
        fat_size,
        num_fats,
        cluster_count,
        blocks_per_cluster: spc,
        fsinfo,
        data_start: start + meta,
        root,
    })
}

/// The FSInfo sector: its block and what it holds, if the volume has a valid one.
fn read_fsinfo<D: BlockDevice>(dev: &D, g: &Geom) -> Result<Option<(u32, Block)>, D::Error> {
    let Some(at) = g.fsinfo else { return Ok(None) };
    let b = read(dev, at)?;
    let valid = le32(&b, 0) == 0x4161_5252 && le32(&b, 484) == 0x6141_7272;
    Ok(valid.then_some((at, b)))
}

/// The block of the FAT where an FSInfo sector says the next free cluster is, or 0.
fn hint(g: &Geom, fsinfo: &Block) -> u32 {
    let hint = le32(fsinfo, 492);
    if g.valid_cluster(hint) {
        g.locate_in_fat(hint).map_or(0, |(blk, _)| blk)
    } else {
        0
    }
}

/// Sets the FSInfo free-cluster count to "unknown" (0xFFFFFFFF) if it is not already. A card that
/// takes no writes can still be read, so that the write fails is no error: the count is only a hint,
/// and the next open tries again. Returns the block of the FAT where the sector says the next free
/// cluster is (0 without a usable hint): only a place to start searching from.
pub(crate) fn invalidate_fsinfo_count<D: BlockDevice>(dev: &D, g: &Geom) -> Result<u32, D::Error> {
    let Some((at, mut b)) = read_fsinfo(dev, g)? else {
        return Ok(0);
    };
    if le32(&b, 488) != 0xFFFF_FFFF {
        b[488..492].fill(0xFF);
        let _ = write(dev, at, &b);
    }
    Ok(hint(g, &b))
}

/// Free clusters in one block of the FAT that a new folder of the store is sure to fit in: two
/// directories, one more cluster for each that they are in, and four small files.
const ROOM: u64 = 16;

/// A search for room on a card before a store is created on it, a few blocks of the FAT at a time.
///
/// embedded-sdmmc looks for a free cluster from the place that the FSInfo sector names, in one call.
/// On a large card that is almost full, or with an old value there, that can read tens of thousands
/// of blocks. This puts a place with room there. Nothing else on the card changes.
pub struct RoomSearch<D> {
    /// Without a limit: only so that the code for the card is the same as that of the store.
    dev: Metered<D>,
    room: Option<Room>,
}

impl<D> core::fmt::Debug for RoomSearch<D> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("RoomSearch")
            .field("room", &self.room)
            .finish_non_exhaustive()
    }
}

#[derive(Debug)]
struct Room {
    g: Geom,
    /// The next FAT block to look at, and how many are left.
    at: u32,
    left: u32,
    /// The first block with any free cluster.
    any: Option<u32>,
}

impl<D: BlockDevice> RoomSearch<D> {
    /// A search on the card `dev`.
    pub fn new(dev: D) -> Self
    where
        D: Clock,
    {
        Self {
            dev: Metered::new(dev),
            room: None,
        }
    }

    /// The card, for [`SdStore::open`](crate::SdStore::open).
    pub fn into_card(self) -> D {
        self.dev.dev
    }

    /// Reads up to `max_blocks` blocks of the FAT, and two more in the first call. `Ok(true)`: the
    /// search is over. `Ok(false)`: call it again.
    ///
    /// # Errors
    ///
    /// [`OpenError::Full`] when the card has no free cluster, [`OpenError::Card`] and
    /// [`OpenError::NotFat`] as for an open.
    pub fn step(&mut self, max_blocks: u32) -> Result<bool, OpenError> {
        let dev = &self.dev;
        let r = match &mut self.room {
            Some(r) => r,
            None => {
                let g = read_geom(dev).map_err(|e| match e {
                    GeomError::Device(_) => OpenError::Card,
                    GeomError::NotFat => OpenError::NotFat,
                })?;
                let Some((_, b)) = read_fsinfo(dev, &g).map_err(|_| OpenError::Card)? else {
                    // Nowhere to put a place. A FAT16 volume has 256 blocks to search at most.
                    return Ok(true);
                };
                self.room.insert(Room {
                    at: hint(&g, &b),
                    left: g.fat_blocks(),
                    any: None,
                    g,
                })
            }
        };
        for _ in 0..max_blocks.max(1) {
            if r.left == 0 {
                // Scattered ones may do. If there are none at all, no open has to look for them.
                return r.found(dev, r.any.ok_or(OpenError::Full)?);
            }
            let (free, _) = count_free_part(dev, &r.g, r.at, 1).map_err(|_| OpenError::Card)?;
            if free >= ROOM {
                return r.found(dev, r.at);
            }
            if free > 0 {
                r.any.get_or_insert(r.at);
            }
            r.at = (r.at + 1) % r.g.fat_blocks();
            r.left -= 1;
        }
        Ok(false)
    }
}

impl Room {
    /// Lets the FSInfo sector name the first cluster of the FAT block `blk`.
    fn found<D: BlockDevice>(&self, dev: &D, blk: u32) -> Result<bool, OpenError> {
        if let Some((at, mut b)) = read_fsinfo(dev, &self.g).map_err(|_| OpenError::Card)? {
            let c = (blk * self.g.per_fat_block()).max(2);
            b[492..496].copy_from_slice(&c.to_le_bytes());
            // As above: only a hint.
            let _ = write(dev, at, &b);
        }
        Ok(true)
    }
}

/// Counts free clusters by reading the whole first FAT.
pub(crate) fn count_free<D: BlockDevice>(dev: &D, g: &Geom) -> Result<u64, D::Error> {
    let mut free = 0u64;
    let mut blk = 0u32;
    loop {
        let (f, next) = count_free_part(dev, g, blk, u32::MAX)?;
        free += f;
        match next {
            Some(n) => blk = n,
            None => return Ok(free),
        }
    }
}

/// Counts the free clusters in up to `max_blocks` FAT blocks from block `from` of the first FAT.
/// Returns the count and the next block to read (`None`: the FAT is done).
pub(crate) fn count_free_part<D: BlockDevice>(
    dev: &D,
    g: &Geom,
    from: u32,
    max_blocks: u32,
) -> Result<(u64, Option<u32>), D::Error> {
    let mut free = 0u64;
    let end = g.cluster_count + 2;
    let per_block = 512 / g.entry_bytes();
    let mut blk = from;
    let mut read_n = 0u32;
    while read_n < max_blocks {
        let first = blk.saturating_mul(per_block);
        if first >= end || blk >= g.fat_size {
            return Ok((free, None));
        }
        let b = read(dev, g.fat_start + blk)?;
        for i in 0..per_block {
            let c = first + i;
            if c >= 2 && c < end && g.get(&b, (i * g.entry_bytes()) as usize) == 0 {
                free += 1;
            }
        }
        blk += 1;
        read_n += 1;
    }
    let done = blk.saturating_mul(per_block) >= end || blk >= g.fat_size;
    Ok((free, (!done).then_some(blk)))
}

/// The first cluster of the directory entry at `entry_block`/`entry_offset`.
pub(crate) fn first_cluster<D: BlockDevice>(
    dev: &D,
    g: &Geom,
    entry_block: u32,
    entry_offset: u32,
) -> Result<u32, D::Error> {
    let b = read(dev, entry_block)?;
    let at = (entry_offset as usize).min(512 - 32);
    let lo = le16(&b, at + 26);
    let hi = if g.fat32 { le16(&b, at + 20) } else { 0 };
    Ok((hi << 16) | lo)
}

/// The length of the cluster chain that starts at `first`, or `None` when it has more than `max`
/// clusters, as a looped one has. Reads at most `max` blocks: the caller passes what the file or
/// directory can validly have, because a crafted chain can be as long as the volume and lie in
/// another FAT block with every link.
pub(crate) fn chain_len<D: BlockDevice>(
    dev: &D,
    g: &Geom,
    first: u32,
    max: u32,
) -> Result<Option<u32>, D::Error> {
    Ok(chain(dev, g, first, max, u32::MAX)?.map(|(clusters, _)| clusters))
}

/// [`chain_len`], and how often the chain goes on in another FAT block: what
/// [`free_chain`] reads and writes. Also `None` when that is more than `max_fat_blocks`.
pub(crate) fn chain<D: BlockDevice>(
    dev: &D,
    g: &Geom,
    first: u32,
    max: u32,
    max_fat_blocks: u32,
) -> Result<Option<(u32, u32)>, D::Error> {
    let mut n = 0u32;
    let mut fat_blocks = 0u32;
    let mut c = first;
    // The FAT block last read: a chain mostly stays within one.
    let mut cur: Option<(u32, Block)> = None;
    while g.valid_cluster(c) {
        if n == max {
            return Ok(None);
        }
        let Some((blk, at)) = g.locate_in_fat(c) else {
            break;
        };
        let b = match cur.take() {
            Some((have, b)) if have == blk => b,
            _ => {
                if fat_blocks == max_fat_blocks {
                    return Ok(None);
                }
                fat_blocks += 1;
                read(dev, g.fat_start + blk)?
            }
        };
        n += 1;
        c = g.get(&b, at);
        cur = Some((blk, b));
    }
    Ok(Some((n, fat_blocks)))
}

/// Frees the cluster chain that starts at `first` (see [`flush_fat`] for the FAT copies) and
/// returns how many clusters it freed. Stops after the end mark or after `cluster_count` steps (a
/// looped chain), and before a cluster that is free already, is marked bad or has a link out of the
/// volume: that one is not changed.
pub(crate) fn free_chain<D: BlockDevice>(dev: &D, g: &Geom, first: u32) -> Result<u32, D::Error> {
    let mut freed = 0u32;
    let mut c = first;
    // The FAT block in work, and whether it was changed.
    let mut cur: Option<(u32, Block, bool)> = None;
    while g.valid_cluster(c) && freed < g.cluster_count {
        let Some((blk, at)) = g.locate_in_fat(c) else {
            break;
        };
        if cur.as_ref().is_none_or(|(n, ..)| *n != blk) {
            if let Some((n, b, true)) = cur.take() {
                flush_fat(dev, g, n, &b)?;
            }
            cur = Some((blk, read(dev, g.fat_start + blk)?, false));
        }
        let (_, b, dirty) = cur.as_mut().expect("loaded just above");
        let next = match g.link(g.get(b, at)) {
            Link::Next(n) => Some(n),
            Link::End => None,
            // The chain is broken: stop rather than free someone else's, or a bad cluster.
            Link::Free | Link::Bad => break,
        };
        g.set(b, at, 0);
        *dirty = true;
        freed += 1;
        match next {
            Some(n) => c = n,
            None => break,
        }
    }
    if let Some((n, b, true)) = cur {
        flush_fat(dev, g, n, &b)?;
    }
    Ok(freed)
}

/// Writes block `blk` of the FAT to the first copy, and to the second one when there are exactly two.
/// embedded-sdmmc does the same: of more copies it only writes the first. To change the others here
/// alone would leave them half up to date, and the number comes from the card: 255 copies would make
/// every change 255 writes.
pub(crate) fn flush_fat<D: BlockDevice>(
    dev: &D,
    g: &Geom,
    blk: u32,
    b: &Block,
) -> Result<(), D::Error> {
    let copies = if g.num_fats == 2 { 2 } else { 1 };
    for copy in 0..copies {
        write(dev, g.fat_start + copy * g.fat_size + blk, b)?;
    }
    Ok(())
}
