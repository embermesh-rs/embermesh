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
    let total = mib * 2048;
    let mut part = vec![0u8; ((total - PART_START) * 512) as usize];
    fatfs::format_volume(
        Cursor::new(&mut part[..]),
        fatfs::FormatVolumeOptions::new()
            .fat_type(kind)
            .bytes_per_cluster(cluster),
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
    /// Blocks read so far.
    pub reads: Rc<Cell<u64>>,
    /// The card stops answering at this read.
    pub fail_read: Rc<Cell<Option<u64>>>,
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
        if self.faults.dead.get() {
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

/// Raw FAT32 check of the image: clusters linked from two places (must never happen),
/// files whose chain is shorter than their size (lost data), and allocated clusters no
/// entry reaches (leaks; expected only after power cuts).
#[derive(Debug, Default, PartialEq, Eq)]
pub struct FatCheck {
    pub crosslinked: u32,
    pub short_chains: u32,
    pub leaked: u32,
}

pub fn fat_check(img: &Image) -> FatCheck {
    let le16 = |b: &[u8], a: usize| u32::from(u16::from_le_bytes([b[a], b[a + 1]]));
    let le32 = |b: &[u8], a: usize| u32::from_le_bytes([b[a], b[a + 1], b[a + 2], b[a + 3]]);
    let bpb = img.get(PART_START);
    let spc = u32::from(bpb[13]);
    let reserved = le16(&bpb, 14);
    let nfats = u32::from(bpb[16]);
    let total = le32(&bpb, 32);
    let fat_size = le32(&bpb, 36);
    let root_clus = le32(&bpb, 44);
    let fat_start = PART_START + reserved;
    let data_start = fat_start + nfats * fat_size;
    let clusters = (total - reserved - nfats * fat_size) / spc;
    let fat = |c: u32| -> u32 {
        let off = c * 4;
        let b = img.get(fat_start + off / 512);
        le32(&b, (off % 512) as usize) & 0x0FFF_FFFF
    };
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
    let mut stack = vec![root_clus];
    while let Some(dc) = stack.pop() {
        let dir_clusters = chain(dc, &mut seen, &mut out);
        'dir: for c in dir_clusters {
            for blk in 0..spc {
                let b = img.get(data_start + (c - 2) * spc + blk);
                for e in b.as_chunks::<32>().0 {
                    if e[0] == 0 {
                        break 'dir;
                    }
                    if e[0] == 0xE5 || e[11] == 0x0F || e[11] & 0x08 != 0 || e[0] == b'.' {
                        continue;
                    }
                    let first = (le16(e, 20) << 16) | le16(e, 26);
                    if e[11] & 0x10 != 0 {
                        stack.push(first);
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

/// The FAT32 layout of a FAT32 image.
pub struct Layout {
    pub fat_start: u32,
    pub fat_size: u32,
    pub num_fats: u32,
    pub data_start: u32,
    pub spc: u32,
}

pub fn layout(img: &Image) -> Layout {
    let bpb = img.get(PART_START);
    let reserved = u32::from(u16::from_le_bytes([bpb[14], bpb[15]]));
    let num_fats = u32::from(bpb[16]);
    let fat_size = le32(&bpb, 36);
    let fat_start = PART_START + reserved;
    Layout {
        fat_start,
        fat_size,
        num_fats,
        data_start: fat_start + num_fats * fat_size,
        spc: u32::from(bpb[13]),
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
    for copy in 0..l.num_fats {
        let blk = l.fat_start + copy * l.fat_size + cluster * 4 / 512;
        let mut b = img.get(blk);
        let at = (cluster * 4 % 512) as usize;
        b[at..at + 4].copy_from_slice(&value.to_le_bytes());
        img.put(blk, &b);
    }
}

pub fn get_fat(img: &Image, cluster: u32) -> u32 {
    let b = img.get(layout(img).fat_start + cluster * 4 / 512);
    le32(&b, (cluster * 4 % 512) as usize) & 0x0FFF_FFFF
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
