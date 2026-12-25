//! Test support: an in-memory card with fault injection, FAT32 images made and read back by
//! the `fatfs` crate (as a PC would), a raw FAT consistency check, and a test RNG.

// Each test binary uses a different part of this shared module.
#![allow(dead_code)]

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::convert::Infallible;
use std::io::{Cursor, Read, Write};
use std::rc::Rc;

use em_sdstore::{
    Conv, Delivery, LogRecord, OpenError, OpenReport, RecordKind, SdStore, StoreConfig,
};
use embedded_sdmmc::{Block, BlockCount, BlockDevice, BlockIdx};
use zeroize::Zeroizing;

/// Partition start (1 MiB, like a real card).
pub const PART_START: u32 = 2048;

/// A sparse card image.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Image {
    pub blocks: BTreeMap<u32, Box<[u8; 512]>>,
    pub num_blocks: u32,
}

impl std::fmt::Debug for Image {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Image({} blocks, {} non-zero)",
            self.num_blocks,
            self.blocks.len()
        )
    }
}

impl Image {
    pub fn get(&self, i: u32) -> [u8; 512] {
        self.blocks.get(&i).map_or([0; 512], |b| **b)
    }

    pub fn put(&mut self, i: u32, b: &[u8; 512]) {
        if b.iter().all(|&x| x == 0) {
            self.blocks.remove(&i);
        } else {
            self.blocks.insert(i, Box::new(*b));
        }
    }

    fn from_bytes(bytes: &[u8]) -> Self {
        let mut img = Image {
            blocks: BTreeMap::new(),
            num_blocks: (bytes.len() / 512) as u32,
        };
        for (i, c) in bytes.as_chunks::<512>().0.iter().enumerate() {
            img.put(i as u32, c);
        }
        img
    }

    fn partition_bytes(&self) -> Vec<u8> {
        let mut v = vec![0u8; ((self.num_blocks - PART_START) * 512) as usize];
        for (&i, b) in self.blocks.range(PART_START..) {
            let at = ((i - PART_START) * 512) as usize;
            v[at..at + 512].copy_from_slice(&b[..]);
        }
        v
    }

    fn set_partition_bytes(&mut self, v: &[u8]) {
        for (i, c) in v.as_chunks::<512>().0.iter().enumerate() {
            self.put(PART_START + i as u32, c);
        }
    }
}

/// A FAT32 card image of `mib` MiB (512-byte clusters), MBR partitioned.
pub fn fat32_image(mib: u32) -> Image {
    fat_image(mib, fatfs::FatType::Fat32, 512)
}

/// A card image with any kind of FAT and cluster size.
pub fn fat_image(mib: u32, kind: fatfs::FatType, cluster: u32) -> Image {
    fat_image_with(mib, kind, cluster, 2)
}

/// The same with one or two copies of the FAT.
pub fn fat_image_with(mib: u32, kind: fatfs::FatType, cluster: u32, fats: u8) -> Image {
    let total = mib * 2048;
    let mut part = vec![0u8; ((total - PART_START) * 512) as usize];
    fatfs::format_volume(
        Cursor::new(&mut part[..]),
        fatfs::FormatVolumeOptions::new()
            .fat_type(kind)
            .bytes_per_cluster(cluster)
            .fats(fats),
    )
    .unwrap();
    let mut img = Image::from_bytes(&part);
    // Shift the partition to PART_START and add the MBR.
    let mut shifted = Image {
        blocks: BTreeMap::new(),
        num_blocks: total,
    };
    for (i, b) in img.blocks.iter() {
        shifted.blocks.insert(i + PART_START, b.clone());
    }
    let mut mbr = [0u8; 512];
    mbr[446 + 4] = match kind {
        fatfs::FatType::Fat32 => 0x0C,
        _ => 0x0E,
    };
    mbr[446 + 8..446 + 12].copy_from_slice(&PART_START.to_le_bytes());
    mbr[446 + 12..446 + 16].copy_from_slice(&(total - PART_START).to_le_bytes());
    mbr[510] = 0x55;
    mbr[511] = 0xAA;
    shifted.put(0, &mbr);
    img = shifted;
    img
}

/// Gives an empty image with two copies of the FAT a third one, which `fatfs` cannot make: what is
/// behind the FATs moves up, and the volume gets larger by that much.
pub fn add_third_fat(img: &mut Image) {
    let l = layout(img);
    assert_eq!(l.num_fats, 2);
    let from = l.fat_start + 2 * l.fat_size;
    let behind = img.blocks.split_off(&from);
    for i in 0..l.fat_size {
        let b = img.get(l.fat_start + i);
        img.put(from + i, &b);
    }
    img.blocks
        .extend(behind.into_iter().map(|(i, b)| (i + l.fat_size, b)));
    img.num_blocks += l.fat_size;
    let total = img.num_blocks - PART_START;
    patch(img, PART_START, 16, &[3]);
    patch(img, PART_START, 19, &[0, 0]);
    patch(img, PART_START, 32, &total.to_le_bytes());
    patch(img, 0, 446 + 12, &total.to_le_bytes());
    assert_eq!(layout(img).clusters, l.clusters);
}

/// A card image as a PC sees it.
pub struct Pc {
    fs: fatfs::FileSystem<Cursor<Vec<u8>>>,
}

impl Pc {
    pub fn mount(img: &Image) -> Self {
        let fs =
            fatfs::FileSystem::new(Cursor::new(img.partition_bytes()), fatfs::FsOptions::new())
                .unwrap();
        Pc { fs }
    }

    /// Names (8.3, uppercase) and sizes in `path` ("" = root), without `.` and `..`.
    pub fn list(&self, path: &str) -> Vec<(String, u64, bool)> {
        let root = self.fs.root_dir();
        let dir = if path.is_empty() {
            root
        } else {
            root.open_dir(path).unwrap()
        };
        dir.iter()
            .map(|e| e.unwrap())
            .filter(|e| e.file_name() != "." && e.file_name() != "..")
            .map(|e| (e.short_file_name(), e.len(), e.is_dir()))
            .collect()
    }

    pub fn read(&self, path: &str) -> Vec<u8> {
        let mut f = self.fs.root_dir().open_file(path).unwrap();
        let mut v = Vec::new();
        f.read_to_end(&mut v).unwrap();
        v
    }

    pub fn free_clusters(&self) -> u32 {
        self.fs.stats().unwrap().free_clusters()
    }
}

/// Faults: cut power at write number `cut_at` (0-based). With `tear`, that write lands half.
#[derive(Clone, Default)]
pub struct Faults {
    pub writes: Rc<Cell<u64>>,
    pub cut_at: Rc<Cell<Option<u64>>>,
    pub tear: Rc<Cell<bool>>,
    pub dead: Rc<Cell<bool>>,
    /// Every write fails; reads work.
    pub read_only: Rc<Cell<bool>>,
    /// Every write arrives and reports an error.
    pub lies: Rc<Cell<bool>>,
    /// Blocks read so far.
    pub reads: Rc<Cell<u64>>,
    /// The card stops answering at this read.
    pub fail_read: Rc<Cell<Option<u64>>>,
    /// The time that a block takes, in microseconds.
    pub block_us: Rc<Cell<u64>>,
}

/// The in-memory card.
#[derive(Clone)]
pub struct Card {
    pub img: Rc<RefCell<Image>>,
    pub faults: Faults,
}

#[derive(Debug)]
pub struct CardError;

impl std::fmt::Display for CardError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("card error")
    }
}

impl std::error::Error for CardError {}

impl Card {
    pub fn new(img: Image) -> Self {
        Card {
            img: Rc::new(RefCell::new(img)),
            faults: Faults::default(),
        }
    }

    pub fn image(&self) -> Image {
        self.img.borrow().clone()
    }
}

impl em_sdstore::Clock for Card {
    fn now_us(&self) -> u64 {
        (self.faults.reads.get() + self.faults.writes.get()) * self.faults.block_us.get()
    }
}

impl BlockDevice for Card {
    type Error = CardError;

    fn read(&self, blocks: &mut [Block], start: BlockIdx) -> Result<(), CardError> {
        if self.faults.dead.get() {
            return Err(CardError);
        }
        if self.faults.fail_read.get() == Some(self.faults.reads.get()) {
            self.faults.dead.set(true);
            return Err(CardError);
        }
        let img = self.img.borrow();
        self.faults
            .reads
            .set(self.faults.reads.get() + blocks.len() as u64);
        for (i, b) in blocks.iter_mut().enumerate() {
            let idx = start.0 + i as u32;
            if idx >= img.num_blocks {
                return Err(CardError);
            }
            b.copy_from_slice(&img.get(idx));
        }
        Ok(())
    }

    fn write(&self, blocks: &[Block], start: BlockIdx) -> Result<(), CardError> {
        if self.faults.dead.get() || self.faults.read_only.get() {
            return Err(CardError);
        }
        let mut img = self.img.borrow_mut();
        for (i, b) in blocks.iter().enumerate() {
            let idx = start.0 + i as u32;
            if idx >= img.num_blocks {
                return Err(CardError);
            }
            let n = self.faults.writes.get();
            if self.faults.cut_at.get() == Some(n) {
                self.faults.dead.set(true);
                if self.faults.tear.get() {
                    let mut t = img.get(idx);
                    t[..256].copy_from_slice(&b[..256]);
                    img.put(idx, &t);
                }
                return Err(CardError);
            }
            self.faults.writes.set(n + 1);
            img.put(idx, b);
        }
        if self.faults.lies.get() {
            return Err(CardError);
        }
        Ok(())
    }

    fn num_blocks(&self) -> Result<BlockCount, CardError> {
        Ok(BlockCount(self.img.borrow().num_blocks))
    }
}

/// A deterministic xorshift RNG (tests only).
pub struct TestRng(pub u64);

impl rand_core::TryRng for TestRng {
    type Error = Infallible;
    fn try_next_u32(&mut self) -> Result<u32, Infallible> {
        self.try_next_u64().map(|v| (v >> 32) as u32)
    }
    fn try_next_u64(&mut self) -> Result<u64, Infallible> {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        Ok(x)
    }
    fn try_fill_bytes(&mut self, dst: &mut [u8]) -> Result<(), Infallible> {
        for c in dst.chunks_mut(8) {
            let v = self.try_next_u64()?.to_le_bytes();
            c.copy_from_slice(&v[..c.len()]);
        }
        Ok(())
    }
}

impl rand_core::TryCryptoRng for TestRng {}

pub type Store = SdStore<Card, TestRng>;

pub fn root(n: u8) -> Zeroizing<[u8; 32]> {
    Zeroizing::new([n; 32])
}

/// Small segments so tests roll often.
pub fn cfg(slots: u16) -> StoreConfig {
    StoreConfig {
        segment_slots: slots,
    }
}

pub fn open(
    card: &Card,
    key: u8,
    seed: u64,
    create: bool,
    min: u64,
    slots: u16,
) -> Result<(Store, OpenReport), OpenError> {
    SdStore::open_with(
        card.clone(),
        root(key),
        TestRng(seed),
        create,
        &mut |_| min,
        cfg(slots),
    )
}

/// Message record number `n`.
pub fn rec(n: u64) -> LogRecord {
    let mut r = LogRecord::new(
        RecordKind::Msg,
        Conv::Channel((n % 5) as u8),
        n,
        1_700_000_000 + n as u32,
    );
    r.set_sender(format!("node{n}").as_bytes()).unwrap();
    r.set_text(format!("message number {n}").as_bytes())
        .unwrap();
    r.delivery = if n.is_multiple_of(2) {
        Delivery::Sent
    } else {
        Delivery::None
    };
    r.outgoing = n.is_multiple_of(2);
    r
}

/// All records, oldest first.
pub fn all(store: &mut Store) -> Result<Vec<u64>, em_sdstore::SdError> {
    let mut v = Vec::new();
    store.read_newest(usize::MAX, &mut |r| v.push(r.uid))?;
    v.reverse();
    Ok(v)
}

pub fn drain(store: &mut Store) {
    while store.step().unwrap() {}
}

/// Raw FAT check of the image: clusters linked from two places (must never happen),
/// files whose chain is shorter than their size (lost data), and allocated clusters no
/// entry reaches (leaks; expected only after power cuts).
#[derive(Debug, Default, PartialEq, Eq)]
pub struct FatCheck {
    pub crosslinked: u32,
    pub short_chains: u32,
    pub leaked: u32,
}

pub fn fat_check(img: &Image) -> FatCheck {
    let l = layout(img);
    let (spc, data_start, clusters) = (l.spc, l.data_start, l.clusters);
    let fat = |c: u32| get_fat(img, c);
    let mut seen = BTreeSet::new();
    let mut out = FatCheck::default();
    let chain = |first: u32, seen: &mut BTreeSet<u32>, out: &mut FatCheck| -> Vec<u32> {
        let mut v = Vec::new();
        let mut c = first;
        while c >= 2 && c < clusters + 2 && v.len() <= clusters as usize {
            if !seen.insert(c) {
                out.crosslinked += 1;
                break;
            }
            v.push(c);
            c = fat(c);
        }
        v
    };
    // `None`: the root directory of FAT16, which has no clusters.
    let mut stack = vec![l.fat32.then_some(l.root_cluster)];
    while let Some(dir) = stack.pop() {
        let runs: Vec<(u32, u32)> = match dir {
            None => vec![(data_start - l.root_blocks, l.root_blocks)],
            Some(dc) => chain(dc, &mut seen, &mut out)
                .into_iter()
                .map(|c| (data_start + (c - 2) * spc, spc))
                .collect(),
        };
        'dir: for (start, blocks) in runs {
            for blk in start..start + blocks {
                let b = img.get(blk);
                for e in b.as_chunks::<32>().0 {
                    if e[0] == 0 {
                        break 'dir;
                    }
                    if e[0] == 0xE5 || e[11] == 0x0F || e[11] & 0x08 != 0 || e[0] == b'.' {
                        continue;
                    }
                    let hi = if l.fat32 { le16(e, 20) } else { 0 };
                    let first = (hi << 16) | le16(e, 26);
                    if e[11] & 0x10 != 0 {
                        stack.push(Some(first));
                    } else {
                        let size = le32(e, 28);
                        let need = size.div_ceil(512 * spc);
                        let got = chain(first, &mut seen, &mut out).len() as u32;
                        if got < need {
                            out.short_chains += 1;
                        }
                    }
                }
            }
        }
    }
    let allocated = (2..clusters + 2).filter(|&c| fat(c) != 0).count() as u32;
    out.leaked = allocated.saturating_sub(seen.len() as u32);
    out
}

/// Files in the identity folder (name, size).
pub fn folder(img: &Image) -> Vec<(String, u64)> {
    let pc = Pc::mount(img);
    let ember = pc.list("EMBER");
    let dir = ember
        .iter()
        .find(|(n, _, d)| *d && n.len() == 8)
        .unwrap()
        .0
        .clone();
    let mut v: Vec<(String, u64)> = pc
        .list(&format!("EMBER/{dir}"))
        .into_iter()
        .map(|(n, s, _)| (n, s))
        .collect();
    v.sort();
    v
}

pub fn folder_name(img: &Image) -> String {
    let pc = Pc::mount(img);
    pc.list("EMBER")
        .into_iter()
        .find(|(n, _, d)| *d && n.len() == 8)
        .unwrap()
        .0
}

/// Overwrites the bytes of a file in the image (it must exist; offset+data within it).
pub fn patch_file(img: &mut Image, path: &str, offset: u64, data: &[u8]) {
    let mut part = img.partition_bytes();
    {
        let fs =
            fatfs::FileSystem::new(Cursor::new(&mut part[..]), fatfs::FsOptions::new()).unwrap();
        let mut f = fs.root_dir().open_file(path).unwrap();
        use std::io::{Seek, SeekFrom};
        f.seek(SeekFrom::Start(offset)).unwrap();
        f.write_all(data).unwrap();
        f.flush().unwrap();
    }
    img.set_partition_bytes(&part);
}

/// Replaces a whole file's content in the image (through fatfs, like a PC).
pub fn replace_file(img: &mut Image, path: &str, data: &[u8]) {
    let mut part = img.partition_bytes();
    {
        let fs =
            fatfs::FileSystem::new(Cursor::new(&mut part[..]), fatfs::FsOptions::new()).unwrap();
        let mut f = fs.root_dir().create_file(path).unwrap();
        f.truncate().unwrap();
        f.write_all(data).unwrap();
        f.flush().unwrap();
    }
    img.set_partition_bytes(&part);
}

/// Deletes a file in the image (through fatfs).
pub fn remove_file(img: &mut Image, path: &str) {
    let mut part = img.partition_bytes();
    {
        let fs =
            fatfs::FileSystem::new(Cursor::new(&mut part[..]), fatfs::FsOptions::new()).unwrap();
        fs.root_dir().remove(path).unwrap();
    }
    img.set_partition_bytes(&part);
}

/// Writes a filler file of `bytes` at the root (through fatfs).
pub fn fill(img: &mut Image, name: &str, bytes: usize) {
    let mut part = img.partition_bytes();
    {
        let fs =
            fatfs::FileSystem::new(Cursor::new(&mut part[..]), fatfs::FsOptions::new()).unwrap();
        let mut f = fs.root_dir().create_file(name).unwrap();
        let chunk = vec![0xA5u8; 1 << 16];
        let mut left = bytes;
        while left > 0 {
            let n = left.min(chunk.len());
            f.write_all(&chunk[..n]).unwrap();
            left -= n;
        }
        f.flush().unwrap();
    }
    img.set_partition_bytes(&part);
}

/// An `.EMB` file as its plaintext block 0 describes it.
#[derive(Debug, Clone)]
pub struct EmbFile {
    pub path: String,
    pub kind: u8,
    pub generation: u32,
    pub size: u64,
}

pub fn emb_files(img: &Image) -> Vec<EmbFile> {
    let dir = folder_name(img);
    let pc = Pc::mount(img);
    let mut v: Vec<EmbFile> = folder(img)
        .into_iter()
        .filter(|(n, _)| n.ends_with(".EMB"))
        .map(|(n, size)| {
            let path = format!("EMBER/{dir}/{n}");
            let b = pc.read(&path);
            EmbFile {
                path,
                kind: b[5],
                generation: u32::from_le_bytes([b[10], b[11], b[12], b[13]]),
                size,
            }
        })
        .collect();
    v.sort_by_key(|f| (f.kind, f.generation));
    v
}

pub fn in_folder(img: &Image, name: &str) -> String {
    format!("EMBER/{}/{name}", folder_name(img))
}

pub fn read_path(img: &Image, path: &str) -> Vec<u8> {
    Pc::mount(img).read(path)
}

pub fn le32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

pub fn le16(b: &[u8], at: usize) -> u32 {
    u32::from(u16::from_le_bytes([b[at], b[at + 1]]))
}

/// The layout of an image.
pub struct Layout {
    pub fat32: bool,
    pub fat_start: u32,
    pub fat_size: u32,
    pub num_fats: u32,
    pub data_start: u32,
    pub spc: u32,
    /// Clusters of the volume: numbers 2..clusters + 2.
    pub clusters: u32,
    /// Blocks of the FAT16 root directory, which end at `data_start`.
    pub root_blocks: u32,
    /// The root directory on FAT32.
    pub root_cluster: u32,
}

impl Layout {
    /// Where the FAT entry of `cluster` is in the first copy: block, offset, bytes.
    pub fn fat_entry(&self, cluster: u32) -> (u32, usize, usize) {
        let n = if self.fat32 { 4 } else { 2 };
        let at = cluster * n;
        (self.fat_start + at / 512, (at % 512) as usize, n as usize)
    }
}

pub fn layout(img: &Image) -> Layout {
    let bpb = img.get(PART_START);
    let num_fats = u32::from(bpb[16]);
    let spc = u32::from(bpb[13]);
    let fat32 = le16(&bpb, 22) == 0;
    let fat_size = if fat32 {
        le32(&bpb, 36)
    } else {
        le16(&bpb, 22)
    };
    let total = match le16(&bpb, 19) {
        0 => le32(&bpb, 32),
        n => n,
    };
    let root_blocks = (le16(&bpb, 17) * 32).div_ceil(512);
    let fat_start = PART_START + le16(&bpb, 14);
    let data_start = fat_start + num_fats * fat_size + root_blocks;
    Layout {
        fat32,
        fat_start,
        fat_size,
        num_fats,
        data_start,
        spc,
        clusters: (PART_START + total - data_start) / spc,
        root_blocks,
        root_cluster: le32(&bpb, 44),
    }
}

/// Every directory entry (block, byte offset) whose 11-byte name is `name`.
pub fn entries(img: &Image, name: &[u8; 11]) -> Vec<(u32, usize)> {
    let data = layout(img).data_start;
    let mut v = Vec::new();
    for (&i, b) in img.blocks.range(data..) {
        for at in (0..512).step_by(32) {
            if &b[at..at + 11] == name && b[at + 11] != 0x0F {
                v.push((i, at));
            }
        }
    }
    v
}

pub fn entry_cluster(img: &Image, (blk, at): (u32, usize)) -> u32 {
    let b = img.get(blk);
    (u32::from(u16::from_le_bytes([b[at + 20], b[at + 21]])) << 16)
        | u32::from(u16::from_le_bytes([b[at + 26], b[at + 27]]))
}

pub fn set_fat(img: &mut Image, cluster: u32, value: u32) {
    let l = layout(img);
    let (blk, at, n) = l.fat_entry(cluster);
    for copy in 0..l.num_fats {
        patch(img, blk + copy * l.fat_size, at, &value.to_le_bytes()[..n]);
    }
}

pub fn get_fat(img: &Image, cluster: u32) -> u32 {
    let (blk, at, n) = layout(img).fat_entry(cluster);
    let b = img.get(blk);
    if n == 4 {
        le32(&b, at) & 0x0FFF_FFFF
    } else {
        le16(&b, at)
    }
}

/// The clusters of the chain that starts at `first`.
pub fn chain_of(img: &Image, first: u32) -> Vec<u32> {
    let l = layout(img);
    let mut v = vec![];
    let mut c = first;
    while c >= 2 && c < l.clusters + 2 && v.len() < l.clusters as usize {
        v.push(c);
        c = get_fat(img, c);
    }
    v
}

/// The first block of cluster `c`.
pub fn block_of(img: &Image, c: u32) -> u32 {
    let l = layout(img);
    l.data_start + (c - 2) * l.spc
}

/// Marks every free cluster of an image as taken but the last `n` free ones, and gives those back.
/// The entries behind the last cluster ([`fat_tail`]) become 0, as most formatters leave them
/// (`fatfs` marks them).
pub fn leave_free(img: &mut Image, n: usize) -> Vec<u32> {
    let end = layout(img).clusters + 2;
    let mut free: Vec<u32> = (2..end).filter(|&c| get_fat(img, c) == 0).collect();
    let left = free.split_off(free.len() - n);
    free.iter().for_each(|&c| set_fat(img, c, 0x0FFF_FFFF));
    let l = layout(img);
    let (blk, at, _) = l.fat_entry(end);
    for copy in 0..l.num_fats {
        patch(img, blk + copy * l.fat_size, at, &vec![0; 512 - at]);
    }
    left
}

/// The entries of the last FAT block that belong to no cluster, of every copy of the FAT.
pub fn fat_tail(img: &Image) -> Vec<Vec<u8>> {
    let l = layout(img);
    let (blk, at, _) = l.fat_entry(l.clusters + 2);
    (0..l.num_fats)
        .map(|c| img.get(blk + c * l.fat_size)[at..].to_vec())
        .collect()
}

pub fn patch(img: &mut Image, blk: u32, at: usize, bytes: &[u8]) {
    let mut b = img.get(blk);
    b[at..at + bytes.len()].copy_from_slice(bytes);
    img.put(blk, &b);
}

/// Puts files into the image (through fatfs), with the folders they need.
pub fn put_files<P: AsRef<str>, B: AsRef<[u8]>>(img: &mut Image, files: &[(P, B)]) {
    let mut part = img.partition_bytes();
    {
        let fs =
            fatfs::FileSystem::new(Cursor::new(&mut part[..]), fatfs::FsOptions::new()).unwrap();
        for (path, data) in files {
            let mut dir = fs.root_dir();
            let mut names: Vec<&str> = path.as_ref().split('/').collect();
            let name = names.pop().unwrap();
            for n in names {
                dir = dir.create_dir(n).unwrap();
            }
            if name.is_empty() {
                continue;
            }
            let mut f = dir.create_file(name).unwrap();
            f.truncate().unwrap();
            f.write_all(data.as_ref()).unwrap();
            f.flush().unwrap();
        }
    }
    img.set_partition_bytes(&part);
}

/// A raw directory entry.
pub fn raw_entry(name: &[u8; 11], attr: u8, cluster: u32, size: u32) -> [u8; 32] {
    let mut e = [0; 32];
    e[..11].copy_from_slice(name);
    e[11] = attr;
    e[20..22].copy_from_slice(&cluster.to_le_bytes()[2..]);
    e[26..28].copy_from_slice(&cluster.to_le_bytes()[..2]);
    e[28..].copy_from_slice(&size.to_le_bytes());
    e
}

/// Writes `data` into these clusters of an image and links them in this order.
pub fn put_chain(img: &mut Image, clusters: &[u32], data: &[u8]) {
    let l = layout(img);
    let mut blocks = data.chunks(512);
    for (i, &c) in clusters.iter().enumerate() {
        for b in 0..l.spc {
            let mut out = [0; 512];
            if let Some(d) = blocks.next() {
                out[..d.len()].copy_from_slice(d);
            }
            img.put(l.data_start + (c - 2) * l.spc + b, &out);
        }
        set_fat(img, c, clusters.get(i + 1).copied().unwrap_or(0x0FFF_FFFF));
    }
    assert!(blocks.next().is_none(), "the clusters hold all of it");
}

/// Points a directory entry at another cluster.
pub fn set_entry_cluster(img: &mut Image, (blk, at): (u32, usize), cluster: u32) {
    let c = cluster.to_le_bytes();
    patch(img, blk, at + 20, &c[2..]);
    patch(img, blk, at + 26, &c[..2]);
}

/// The most card blocks read and written in one call of [`Meter::step`].
#[derive(Default, Debug, Clone, Copy)]
pub struct Meter {
    pub reads: u64,
    pub writes: u64,
    pub steps: u64,
}

/// What no step may exceed.
pub const STEP_READS: u64 = 17;
pub const STEP_WRITES: u64 = 16;

impl Meter {
    /// Runs one step and fails when it reads or writes more than a step may.
    pub fn step<T>(&mut self, card: &Card, f: impl FnOnce() -> T) -> T {
        let (r, w) = (card.faults.reads.get(), card.faults.writes.get());
        let v = f();
        let (r, w) = (card.faults.reads.get() - r, card.faults.writes.get() - w);
        assert!(r <= STEP_READS && w <= STEP_WRITES, "{r} reads, {w} writes");
        self.reads = self.reads.max(r);
        self.writes = self.writes.max(w);
        self.steps += 1;
        assert!(self.steps < 200_000, "the steps never end");
        v
    }
}
