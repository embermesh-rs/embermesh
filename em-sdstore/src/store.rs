//! The card store: folder, header, manifest, journal segments, snapshots, recovery, retention,
//! export and backup files.

use alloc::vec;
use alloc::vec::Vec;
use core::fmt;
use core::ops::ControlFlow;

use embedded_sdmmc::{
    BlockDevice, Mode, RawDirectory, RawFile, RawVolume, ShortFileName, TimeSource, Timestamp,
    VolumeIdx, VolumeManager,
};
use rand_core::CryptoRng;
use zeroize::Zeroizing;

use crate::crypto::{self, BLOCK, Key, Opened, PAYLOAD, file_ad};
use crate::export::{
    self, CARRY_CAP, CHANNEL_ENTRY_LEN, CONTACT_RECORD_LEN, Export, ExportMeta, Phase, SegPlan,
};
use crate::fat::{self, Geom, GeomError, Link};
use crate::header::{self, HEADER_LEN};
use crate::keys;
use crate::manifest::{self, KIND_SEGMENT, MAX_SEGMENTS, Manifest, SegEntry, SnapEntry};
use crate::meter::{Clock, Metered};
use crate::record::{LogRecord, RecordKind};
use crate::walk::{ChainPos, DirScan, Next, Walk};

const MAX_DIRS: usize = 4;
const MAX_FILES: usize = 8;
type Vm<D> = VolumeManager<D, FixedTime, MAX_DIRS, MAX_FILES, 1>;

/// Record slots in a full 1 MiB journal segment (block 0 is the plaintext file header).
pub const SEGMENT_SLOTS: u16 = 2047;
/// The most blocks of the identity folder or of `BACKUPS`: room for 8192 files, twice the most
/// journal segments a manifest lists. A longer one is damaged or crafted.
pub(crate) const FOLDER_BLOCKS_MAX: u32 = 512;
/// The most blocks that one [`SdStore::open`] reads and writes. It is one call, in which nothing else
/// runs. The largest store that a node makes needs about half of it to be rebuilt without its
/// manifests, and a tenth with them (see the test `the_largest_store_opens_with_a_wide_margin`). A
/// card that needs more is crafted, or full of files that do not belong there.
const OPEN_BLOCKS: u32 = 40_000;
/// The longest that an open may take, as cards differ: the node's watchdog waits 30 s, some of which
/// may be over when it begins. All but [`WRITES_US`] of it is for reading: the largest store can be
/// rebuilt in that at up to 1.0 ms for a block, and opened with its manifests at up to 11 ms.
const OPEN_US: u64 = 23_000_000;
/// The most blocks that embedded-sdmmc reads to look through the folder for a name: with each cluster
/// also its block of the FAT, and a cluster may be one block.
const SEARCH_BLOCKS_MAX: u32 = 2 * FOLDER_BLOCKS_MAX;
/// What must be left of both limits before an open changes the card: enough to write a header copy and
/// a manifest, each of which looks through the folder twice and takes a cluster for each block.
const WRITES_BLOCKS: u32 = 4 * SEARCH_BLOCKS_MAX + 16 * manifest::MAX_BLOCKS as u32;
const WRITES_US: u64 = 3_000_000;
/// The most blocks of the FAT that the clusters of an unlisted file may lie in to be deleted: to do it
/// takes no more than [`WRITES_BLOCKS`] then. The largest snapshot takes 256 if it is in one piece.
const DELETE_FAT_BLOCKS: u32 = 800;
const _: () = assert!(delete_cost(DELETE_FAT_BLOCKS) <= WRITES_BLOCKS);
/// Unlisted files that an open tries to delete at most. To delete one can read the whole folder three
/// times: the rest goes with the next opens.
const ORPHANS_REMOVED_MAX: usize = 8;
/// Unlisted files without a header of this store that an open looks into, to delete the empty ones.
const ORPHANS_LOOKED_AT: u16 = 64;
/// Blocks written per [`SdStore::step`] unit (preallocation, snapshot chunks).
const UNIT: u32 = 8;
/// Largest snapshot, in bytes.
pub const MAX_SNAPSHOT: usize = 16 << 20;
/// Records read per file open while exporting, and per [`SdStore::newest_step`].
pub(crate) const EXPORT_BATCH: u16 = 8;

const FILE_MAGIC: &[u8; 4] = b"EMSF";
const FILE_VERSION: u8 = 1;

const README: &[u8] = b"EmberMesh storage folder\r\n\
\r\n\
The folders in here hold this card's EmberMesh data (messages, contacts, channels),\r\n\
encrypted with a key that comes from the node's private key. Only the node that wrote a\r\n\
folder can read it. If the node's key is lost (wipe, new identity), the folder cannot be\r\n\
read by anyone. Make backups from the node's Storage screen.\r\n\
\r\n\
Backups are in the BACKUPS folder at the card root, as age files protected by the\r\n\
passphrase the node showed you. Decrypt one with `age -d BACKUP01.AGE > backup.jsonl`\r\n\
(or rage). Do not edit or rename files in here.\r\n";

/// Card timestamps are fixed at 2000-01-01 (the node has no reliable calendar time).
#[derive(Debug, Clone, Copy, Default)]
pub struct FixedTime;

impl TimeSource for FixedTime {
    fn get_timestamp(&self) -> Timestamp {
        Timestamp {
            year_since_1970: 30,
            zero_indexed_month: 0,
            zero_indexed_day: 0,
            hours: 0,
            minutes: 0,
            seconds: 0,
        }
    }
}

/// Why [`SdStore::open`] failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenError {
    /// No MBR with a FAT16/FAT32 first partition ("format it as FAT32 on a computer").
    NotFat,
    /// The card did not answer or reported an error.
    Card,
    /// Both header copies fail to authenticate while the folder holds data. The folder is
    /// never written in this state.
    HeaderDamaged,
    /// There is no folder for this identity and `create` was false.
    NoFolder,
    /// The card is full, so the folder cannot be created or opened.
    Full,
    /// Another filesystem error (too many entries, malformed directory), more to read than one open
    /// may, or too little memory for the list of the files.
    Fs,
}

impl fmt::Display for OpenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NotFat => "card is not FAT16/FAT32",
            Self::Card => "card error",
            Self::HeaderDamaged => "storage header damaged",
            Self::NoFolder => "no storage folder for this identity",
            Self::Full => "card full",
            Self::Fs => "filesystem error",
        })
    }
}

impl core::error::Error for OpenError {}

/// Why a store operation failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SdError {
    /// The card did not answer or reported an error; reopen the store after a re-probe.
    Card,
    /// The card (or the backup numbering) is full, or a snapshot is too large.
    Full,
    /// Committed data is missing or fails to authenticate.
    Corrupt,
    /// Another filesystem error.
    Fs,
    /// The card's manifest is older than the node expects; nothing is written until
    /// [`SdStore::accept_rollback`].
    RollbackPending,
}

impl fmt::Display for SdError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Card => "card error",
            Self::Full => "card full",
            Self::Corrupt => "stored data damaged",
            Self::Fs => "filesystem error",
            Self::RollbackPending => "card is older than expected",
        })
    }
}

impl core::error::Error for SdError {}

fn sd_err<E: core::error::Error>(e: embedded_sdmmc::Error<E>) -> SdError {
    use embedded_sdmmc::Error as E;
    match e {
        E::DeviceError(_) => SdError::Card,
        E::DiskFull | E::NotEnoughSpace => SdError::Full,
        _ => SdError::Fs,
    }
}

/// The blocks that it takes to delete a file whose clusters are in `fat_blocks` blocks of the FAT: its
/// entry is searched for three times (to find its clusters, and twice by embedded-sdmmc, which deletes
/// it), and each FAT block is read, and written to both copies.
const fn delete_cost(fat_blocks: u32) -> u32 {
    3 * SEARCH_BLOCKS_MAX + 16 + 3 * fat_blocks
}

/// Room in `v` for `n` more, or an error: the card says how many files there are.
fn reserve<T>(v: &mut Vec<T>, n: usize) -> Result<(), SdError> {
    v.try_reserve(n).map_err(|_| SdError::Fs)
}

fn open_err(e: SdError) -> OpenError {
    match e {
        SdError::Card => OpenError::Card,
        SdError::Full => OpenError::Full,
        _ => OpenError::Fs,
    }
}

/// What [`SdStore::open`] found.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct OpenReport {
    /// The folder was created now (first use of this card by this identity).
    pub created: bool,
    /// Folders of other identities in `EMBER/` (never touched).
    pub other_ids: u8,
    /// The store is read-only until [`SdStore::accept_rollback`], and nothing was deleted or
    /// committed: the newest manifest is older than `min_counter`, or (with `rebuilt`) the
    /// manifests had to be rebuilt while the node expected a counter for this card
    /// (`min_counter > 0`), so how old the card's data is cannot be checked.
    pub rolled_back: bool,
    /// Both manifests failed; the journal was rebuilt from segments whose first slot
    /// authenticates (and snapshots that fully authenticate). With `min_counter > 0` the rebuilt
    /// manifest is held like a rollback (see `rolled_back`) and committed only once accepted;
    /// with 0 (a card the node has no counter for) it is committed at once.
    pub rebuilt: bool,
    /// Files no manifest lists that were removed: ones never written past their header, and
    /// authentic ones the manifest has superseded.
    pub orphans_removed: u16,
    /// Files no manifest lists that were kept: authentic ones newer than the manifest, and ones
    /// whose data does not authenticate (never deleted, as they may be ours).
    pub orphans_kept: u16,
    /// A listed file is missing or a committed slot fails: data was lost or altered.
    pub corrupt: bool,
    /// The folder's card id (the key of the rollback-counter entry).
    pub card_id: [u8; 16],
    /// The committed manifest counter.
    pub counter: u64,
}

/// The snapshot kinds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SnapKind {
    /// Concatenated 152-byte contact records (the full contact list).
    Contacts,
    /// Concatenated 69-byte entries: channel index u8 + the 68-byte channel record.
    Channels,
}

impl SnapKind {
    fn kind(self) -> u8 {
        match self {
            Self::Contacts => 2,
            Self::Channels => 3,
        }
    }
}

/// Card usage.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Usage {
    /// Data area size.
    pub total_bytes: u64,
    /// Free space.
    pub free_bytes: u64,
    /// Space the journal segments take (full segment size each).
    pub journal_bytes: u64,
    /// Journal segments.
    pub segments: u32,
}

impl Usage {
    /// Used space in percent (0..=100).
    pub fn used_percent(&self) -> u8 {
        if self.total_bytes == 0 {
            return 100;
        }
        let used = self.total_bytes.saturating_sub(self.free_bytes);
        (used.saturating_mul(100) / self.total_bytes).min(100) as u8
    }
}

/// The retention policy: warn at `warn_percent` used, delete the oldest segments when less than a
/// small reserve is free. The reserve is an amount, not a share, because the rest of the card
/// belongs to the user's own files: those must not cost the history.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Retention {
    /// Show the "card almost full" warning from this fill level.
    pub warn_percent: u8,
    /// [`SdStore::prune`] deletes oldest segments while less than this many bytes are free.
    pub reserve_bytes: u64,
    /// The reserve is never more than this share of the card.
    pub reserve_percent: u8,
}

impl Default for Retention {
    fn default() -> Self {
        Self {
            warn_percent: 80,
            reserve_bytes: 64 << 20,
            reserve_percent: 10,
        }
    }
}

impl Retention {
    /// `true` when the warning should show.
    pub fn should_warn(&self, u: &Usage) -> bool {
        u.used_percent() >= self.warn_percent
    }

    /// The bytes that should stay free on a card of `total_bytes`.
    pub fn reserve(&self, total_bytes: u64) -> u64 {
        let share = total_bytes.saturating_mul(u64::from(self.reserve_percent)) / 100;
        share.min(self.reserve_bytes)
    }

    /// `true` when less than the reserve is free.
    pub fn should_prune(&self, u: &Usage) -> bool {
        u.free_bytes < self.reserve(u.total_bytes)
    }
}

/// Store tuning. Only tests change it; cards always use the default.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StoreConfig {
    /// Record slots per journal segment (1..=[`SEGMENT_SLOTS`]).
    pub segment_slots: u16,
}

impl Default for StoreConfig {
    fn default() -> Self {
        Self {
            segment_slots: SEGMENT_SLOTS,
        }
    }
}

/// A backup file being written (`BACKUPS/BACKUPnn.AGE` at the card root).
pub struct BackupFile {
    raw: RawFile,
    dir: RawDirectory,
    number: u8,
    len: u32,
}

impl BackupFile {
    /// The backup number (`nn` in the name, 1..=99).
    pub fn number(&self) -> u8 {
        self.number
    }

    /// The 8.3 file name, e.g. `BACKUP01.AGE`.
    pub fn name(&self) -> [u8; 12] {
        backup_name(self.number)
    }

    /// Bytes written so far.
    pub fn len(&self) -> u32 {
        self.len
    }

    /// `true` when nothing was written yet.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

impl fmt::Debug for BackupFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BackupFile")
            .field("number", &self.number)
            .field("len", &self.len)
            .finish_non_exhaustive()
    }
}

fn backup_name(n: u8) -> [u8; 12] {
    let mut b = *b"BACKUP00.AGE";
    b[6] = b'0' + n / 10;
    b[7] = b'0' + n % 10;
    b
}

/// The number of a `BACKUPnn.AGE` name, from its 8.3 base name and extension.
fn backup_number(base: &[u8], ext: &[u8]) -> Option<u8> {
    if ext != b"AGE" || base.len() != 8 || !base.starts_with(b"BACKUP") {
        return None;
    }
    let (t, u) = (base[6], base[7]);
    if !t.is_ascii_digit() || !u.is_ascii_digit() {
        return None;
    }
    Some((t - b'0') * 10 + (u - b'0'))
}

fn hex8(v: u32) -> [u8; 8] {
    const H: &[u8; 16] = b"0123456789ABCDEF";
    let mut b = [0u8; 8];
    for (i, o) in b.iter_mut().enumerate() {
        *o = H[((v >> (28 - 4 * i)) & 15) as usize];
    }
    b
}

fn emb_name(id: u32) -> [u8; 12] {
    let mut b = *b"00000000.EMB";
    b[..8].copy_from_slice(&hex8(id));
    b
}

fn as_str(b: &[u8]) -> &str {
    core::str::from_utf8(b).expect("names are built from ASCII")
}

fn parse_hex8(b: &[u8]) -> Option<u32> {
    if b.len() != 8 {
        return None;
    }
    let mut v = 0u32;
    for &c in b {
        let d = match c {
            b'0'..=b'9' => c - b'0',
            b'A'..=b'F' => c - b'A' + 10,
            _ => return None,
        };
        v = (v << 4) | u32::from(d);
    }
    Some(v)
}

/// Bytes of a snapshot stream (`len u32 LE | data`) split into chunks.
fn chunks_for(len: u32) -> u32 {
    (len as usize + 4).div_ceil(PAYLOAD) as u32
}

/// The filesystem side: the volume manager, handles and free-space tracking.
pub(crate) struct Io<D: BlockDevice> {
    vm: Vm<D>,
    vol: RawVolume,
    root: RawDirectory,
    dir: RawDirectory,
    pub(crate) geom: Geom,
    pub(crate) free: Option<u64>,
    /// The free-cluster count in progress ([`SdStore::usage_step`]): the next FAT block and the
    /// free clusters counted before it. Any allocation or deletion starts it over.
    scan: Option<(u32, u64)>,
    /// First cluster of the identity folder (its growth is charged to `free`).
    pub(crate) dir_first: u32,
    /// The FAT block where [`Walk::claim`] looks for free clusters first.
    pub(crate) alloc_at: u32,
}

impl<D: BlockDevice> Io<D> {
    fn open(&self, dir: RawDirectory, name: &[u8], mode: Mode) -> Result<RawFile, SdError> {
        self.vm
            .open_file_in_dir(dir, as_str(name), mode)
            .map_err(sd_err)
    }

    fn exists(&self, dir: RawDirectory, name: &[u8]) -> Result<bool, SdError> {
        match self.vm.find_directory_entry(dir, as_str(name)) {
            Ok(_) => Ok(true),
            Err(embedded_sdmmc::Error::NotFound) => Ok(false),
            Err(e) => Err(sd_err(e)),
        }
    }

    fn len(&self, raw: RawFile) -> Result<u32, SdError> {
        self.vm.file_length(raw).map_err(sd_err)
    }

    fn close(&self, raw: RawFile) -> Result<(), SdError> {
        self.vm.close_file(raw).map_err(sd_err)
    }

    /// Block `idx` of the file, or `None` past its end.
    fn read_block(&self, raw: RawFile, idx: u32) -> Result<Option<[u8; BLOCK]>, SdError> {
        let off = idx.checked_mul(BLOCK as u32).ok_or(SdError::Fs)?;
        let len = self.len(raw)?;
        if off.checked_add(BLOCK as u32).is_none_or(|end| end > len) {
            return Ok(None);
        }
        self.vm.file_seek_from_start(raw, off).map_err(sd_err)?;
        let mut b = [0u8; BLOCK];
        let n = self.vm.read(raw, &mut b).map_err(sd_err)?;
        Ok((n == BLOCK).then_some(b))
    }

    /// Reads up to `max` bytes from the start of the file.
    fn read_all(&self, raw: RawFile, max: usize) -> Result<Zeroizing<Vec<u8>>, SdError> {
        let len = (self.len(raw)? as usize).min(max);
        let mut v = Zeroizing::new(vec![0u8; len]);
        self.vm.file_seek_from_start(raw, 0).map_err(sd_err)?;
        let mut at = 0;
        while at < len {
            let n = self.vm.read(raw, &mut v[at..]).map_err(sd_err)?;
            if n == 0 {
                break;
            }
            at += n;
        }
        v.truncate(at);
        Ok(v)
    }

    /// Writes `data` at `off`, zero-filling any gap. `len` tracks the file length, also when the
    /// write fails halfway; with `persist`, a write that grows the file updates its directory entry
    /// at once, also then: a later write inside `len` does not, and without the entry a power cut
    /// would lose it.
    fn write_at(
        &mut self,
        raw: RawFile,
        off: u32,
        data: &[u8],
        len: &mut u32,
        persist: bool,
    ) -> Result<(), SdError> {
        let end = u32::try_from(data.len())
            .ok()
            .and_then(|n| off.checked_add(n))
            .ok_or(SdError::Full)?;
        let before = *len;
        // Known to be full: do not search the whole FAT for a cluster that is not there.
        let clusters = |len: u32| self.geom.clusters_for(u64::from(len));
        if self.free == Some(0) && clusters(end) > clusters(before) {
            return Err(SdError::Full);
        }
        let mut r = Ok(());
        while r.is_ok() && *len < off {
            let n = (off - *len).min(BLOCK as u32);
            r = self.write_part(raw, *len, &[0u8; BLOCK][..n as usize], len);
        }
        if r.is_ok() {
            r = self.write_part(raw, off, data, len);
            debug_assert!(r.is_err() || *len >= end);
        }
        if *len > before {
            self.restart_scan();
            if let Some(f) = self.free.as_mut() {
                let grown = self.geom.clusters_for(u64::from(*len))
                    - self.geom.clusters_for(u64::from(before));
                *f = f.saturating_sub(grown);
            }
        }
        let flushed = if *len > before && persist {
            self.vm.flush_file(raw).map_err(sd_err)
        } else {
            Ok(())
        };
        // The error of the write counts, whatever came of the flush.
        if let Err(mut e) = r {
            // embedded-sdmmc calls every failed allocation a full card. With room left, it was
            // the card that failed.
            if e == SdError::Full && self.free.is_some_and(|f| f > 0) {
                e = SdError::Card;
            }
            self.forget_free_after(e);
            return Err(e);
        }
        flushed
    }

    /// Writes `data` at `at` and moves `len` to where the write came, also when it fails.
    fn write_part(&self, raw: RawFile, at: u32, data: &[u8], len: &mut u32) -> Result<(), SdError> {
        self.vm.file_seek_from_start(raw, at).map_err(sd_err)?;
        let r = self.vm.write(raw, data).map_err(sd_err);
        *len = (*len).max(self.vm.file_offset(raw).map_err(sd_err)?);
        r
    }

    /// After a failed write that may have taken a cluster nothing tells of, the free space is not
    /// known any more. A full card takes none, so there the count stays: it is needed right then, and
    /// to count again reads the whole FAT.
    fn forget_free_after(&mut self, e: SdError) {
        if e != SdError::Full {
            self.free = None;
            self.scan = None;
        }
    }

    /// The first cluster of the entry `name` in `parent` (0 if it has none).
    fn first_cluster(&self, parent: RawDirectory, name: &[u8]) -> Result<u32, SdError> {
        let e = self
            .vm
            .find_directory_entry(parent, as_str(name))
            .map_err(sd_err)?;
        let g = self.geom;
        self.vm
            .device(|d| fat::first_cluster(d, &g, e.entry_block.0, e.entry_offset))
            .map_err(|_| SdError::Card)
    }

    /// The bytes of the open file `raw` (the entry `name` in the folder) that have clusters: its
    /// size, or less if the card is damaged and the cluster chain ends early. A write past them
    /// allocates, whatever the size in the directory says. Also whether the chain ends within the
    /// clusters of the largest segment: if not, it is a loop or leads into something else, and
    /// nothing may be written to it.
    fn backed_len(&self, raw: RawFile, name: &[u8]) -> Result<(u32, bool), SdError> {
        let len = self.len(raw)?;
        let g = self.geom;
        let first = self.first_cluster(self.dir, name)?;
        let max = (u32::from(SEGMENT_SLOTS) + 1).div_ceil(g.blocks_per_cluster);
        let clusters = self
            .vm
            .device(|d| fat::chain_len(d, &g, first, max))
            .map_err(|_| SdError::Card)?;
        let backed = u64::from(clusters.unwrap_or(max)) * g.cluster_bytes();
        let backed = u32::try_from(backed).map_or(len, |b| b.min(len));
        Ok((backed, clusters.is_some()))
    }

    /// The clusters of the directory that starts at `first`. One with more than
    /// [`FOLDER_BLOCKS_MAX`] blocks, looped or not, is [`SdError::Fs`].
    fn dir_len(&self, first: u32) -> Result<u32, SdError> {
        let g = self.geom;
        let max = FOLDER_BLOCKS_MAX.div_ceil(g.blocks_per_cluster);
        self.vm
            .device(|d| fat::chain_len(d, &g, first, max))
            .map_err(|_| SdError::Card)?
            .ok_or(SdError::Fs)
    }

    /// Runs `f`, which may add an entry to the directory starting at `dir_first`, and charges
    /// any clusters the directory grew by to the free count.
    fn tracking_dir<T>(
        &mut self,
        dir_first: u32,
        f: impl FnOnce(&mut Self) -> Result<T, SdError>,
    ) -> Result<T, SdError> {
        if self.free.is_none() || dir_first == 0 {
            self.restart_scan();
            return f(self);
        }
        let before = self.dir_len(dir_first)?;
        let r = f(self);
        let after = match self.dir_len(dir_first) {
            Ok(n) => n,
            // It has just grown past the most: `f` did its work, only its cost is not known.
            Err(SdError::Fs) => {
                self.forget_free_after(SdError::Fs);
                return r;
            }
            Err(e) => {
                self.forget_free_after(e);
                return Err(e);
            }
        };
        if let Some(free) = self.free.as_mut() {
            *free = free.saturating_sub(u64::from(after.saturating_sub(before)));
        }
        r
    }

    /// Creates (or opens) a file in the identity folder, tracking the folder's growth.
    fn open_in_dir(&mut self, name: &[u8], mode: Mode) -> Result<RawFile, SdError> {
        let (dir, first) = (self.dir, self.dir_first);
        self.tracking_dir(first, |io| io.open(dir, name, mode))
    }

    /// Writes a whole small file.
    fn write_file(&mut self, dir: RawDirectory, name: &[u8], data: &[u8]) -> Result<(), SdError> {
        let raw = self.open(dir, name, Mode::ReadWriteCreateOrTruncate)?;
        let mut len = 0;
        let r = self.write_at(raw, 0, data, &mut len, false);
        let c = self.close(raw);
        r.and(c)
    }

    /// Deletes a closed file and frees its clusters (embedded-sdmmc only drops the entry).
    /// A missing file is not an error.
    fn delete(&mut self, dir: RawDirectory, name: &[u8]) -> Result<(), SdError> {
        let sfn = ShortFileName::create_from_str(as_str(name)).map_err(|_| SdError::Fs)?;
        match self.delete_sfn(dir, sfn) {
            Err(SdError::Fs) if !self.exists(dir, name)? => Ok(()),
            r => r,
        }
    }

    /// [`delete`](Self::delete) for a file that may stay until the next open: `false` when the card
    /// failed. A card that is gone fails again at the next read.
    fn delete_if_writable(&mut self, dir: RawDirectory, name: &[u8]) -> Result<bool, SdError> {
        match self.delete(dir, name) {
            Ok(()) => Ok(true),
            Err(SdError::Card) => {
                // embedded-sdmmc still has the block as it was to be written. This empties its cache.
                self.vm.device(|_| ());
                Ok(false)
            }
            Err(e) => Err(e),
        }
    }

    /// Deletes the closed file whose directory entry has exactly the 8.3 name `sfn` (as listed:
    /// any bytes, never turned into text and back) and frees its clusters. A missing entry is
    /// [`SdError::Fs`].
    fn delete_sfn(&mut self, dir: RawDirectory, sfn: ShortFileName) -> Result<(), SdError> {
        let entry = self
            .vm
            .find_directory_entry(dir, sfn)
            .map_err(|e| match e {
                embedded_sdmmc::Error::NotFound => SdError::Fs,
                e => sd_err(e),
            })?;
        let g = self.geom;
        let first = self
            .vm
            .device(|d| fat::first_cluster(d, &g, entry.entry_block.0, entry.entry_offset))
            .map_err(|_| SdError::Card)?;
        // Entry first, then the chain: a cut in between leaks clusters, never cross-links.
        self.vm.delete_entry_in_dir(dir, sfn).map_err(sd_err)?;
        let freed = self
            .vm
            .device(|d| fat::free_chain(d, &g, first))
            .map_err(|_| SdError::Card)?;
        self.restart_scan();
        if let Some(f) = self.free.as_mut() {
            *f += u64::from(freed);
        }
        Ok(())
    }

    /// Runs one bounded step (see [`Walk`]) and charges the clusters it took or freed to the free
    /// count, also when it fails after that. The access to the device empties the block cache of
    /// embedded-sdmmc, so nothing there is out of date afterwards.
    pub(crate) fn walk<T>(
        &mut self,
        f: impl FnOnce(&mut Walk<'_, D>) -> Result<T, SdError>,
    ) -> Result<T, SdError> {
        let g = self.geom;
        let (r, taken, freed) = self.vm.device(|d| {
            let mut w = Walk::new(d, g);
            let r = f(&mut w);
            (r, w.taken, w.freed)
        });
        if taken != 0 || freed != 0 {
            self.restart_scan();
            if let Some(f) = self.free.as_mut() {
                *f = f.saturating_sub(u64::from(taken)) + u64::from(freed);
            }
        }
        r
    }

    /// The FAT changed while the free count is not known yet: count again from the start.
    fn restart_scan(&mut self) {
        if self.free.is_none() {
            self.scan = None;
        }
    }

    /// The `.EMB` files in the folder, by its entries, in the order of their ids: to open one by its
    /// name would look through the folder again, which takes minutes with thousands of files. Of
    /// entries with the same name only the first one, which is the one that the name stands for.
    fn list_emb(&mut self) -> Result<Vec<EmbEntry>, SdError> {
        let mut files = Vec::new();
        // A folder whose creation a power cut has ended has no cluster, which embedded-sdmmc takes
        // for the root directory.
        let mut scan = match self.dir_first {
            0 => DirScan::root(&self.geom, FOLDER_BLOCKS_MAX),
            first => DirScan::dir(first, FOLDER_BLOCKS_MAX),
        };
        loop {
            let more = self.walk(|w| {
                loop {
                    let next = match scan.next(w) {
                        // A power cut while the folder grew: its last cluster has no end mark yet.
                        Err(SdError::Fs) if w.link(scan.cluster())? == Link::Free => Next::End,
                        r => r?,
                    };
                    match next {
                        Next::Entry(e) => {
                            let name = e.name();
                            if e.is_file()
                                && name[8..] == *b"EMB"
                                && let Some(id) = parse_hex8(&name[..8])
                            {
                                reserve(&mut files, 1)?;
                                files.push(EmbEntry {
                                    id,
                                    at: files.len() as u32,
                                    first: e.cluster(w.geom()),
                                    size: e.size(),
                                });
                            }
                        }
                        Next::Pause => return Ok(true),
                        Next::End => return Ok(false),
                        // As for `dir_len`: damaged or crafted.
                        Next::Limit => return Err(SdError::Fs),
                    }
                }
            })?;
            if !more {
                break;
            }
        }
        crate::small_sort::sort_by_key(&mut files, |f| (f.id, f.at));
        files.dedup_by_key(|f| f.id);
        Ok(files)
    }

    /// Hands the blocks of the file `f` from `idx` on to `each`, until that returns `false` or the
    /// file ends, also where its clusters do.
    fn read_run(
        &mut self,
        f: &EmbEntry,
        mut idx: u32,
        each: &mut dyn FnMut(u32, &[u8; BLOCK]) -> bool,
    ) -> Result<(), SdError> {
        let mut at = ChainPos::new(f.first);
        let end = f.size / BLOCK as u32;
        loop {
            let done = self.walk(|w| {
                while idx < end {
                    match at.seek(w, idx) {
                        Ok(Some(block)) => {
                            if !each(idx, &w.read(block)?.contents) {
                                break;
                            }
                            idx += 1;
                        }
                        Ok(None) => return Ok(false),
                        Err(SdError::Fs) => break,
                        Err(e) => return Err(e),
                    }
                }
                Ok(true)
            })?;
            if done {
                return Ok(());
            }
        }
    }

    /// Block `idx` of the file `f`, or `None` past its end. `at` is where the last read of it was.
    fn read_emb(
        &mut self,
        f: &EmbEntry,
        at: &mut ChainPos,
        idx: u32,
    ) -> Result<Option<[u8; BLOCK]>, SdError> {
        if idx >= f.size / BLOCK as u32 {
            return Ok(None);
        }
        loop {
            let b = self.walk(|w| match at.seek(w, idx)? {
                Some(block) => w.read(block).map(Some),
                None => Ok(None),
            })?;
            if let Some(b) = b {
                return Ok(Some(b.contents));
            }
        }
    }
}

/// An `.EMB` file as its directory entry tells of it.
#[derive(Clone, Copy)]
struct EmbEntry {
    id: u32,
    /// Its place among the entries.
    at: u32,
    /// The first cluster, unchecked; 0 for none.
    first: u32,
    /// The size in bytes.
    size: u32,
}

/// An open journal segment file.
struct SegFile {
    raw: RawFile,
    seg_no: u32,
    file_id: u32,
    key: Key,
    len: u32,
    /// The next free slot.
    append: u16,
    /// Message records in the slots before `append`; `None` while not known (a segment listed
    /// by a version 1 or a rebuilt manifest, until [`SdStore::recount_step`] counts it).
    msgs: Option<u16>,
}

/// Whether a journal slot's plaintext is a message record (not a delivery or mark-read one).
fn is_msg(pt: &[u8; PAYLOAD]) -> bool {
    LogRecord::from_bytes(pt).is_some_and(|r| r.kind == RecordKind::Msg)
}

impl SegFile {
    fn capacity(&self, max: u16) -> u16 {
        ((self.len / BLOCK as u32).saturating_sub(1)).min(u32::from(max)) as u16
    }
}

/// Authenticates chunk `i` of a snapshot, read as `b`.
fn open_chunk(
    e: &SnapEntry,
    key: &Key,
    i: u32,
    b: &[u8; BLOCK],
) -> Result<Zeroizing<[u8; PAYLOAD]>, SdError> {
    let idx = i + 1;
    let last = idx == chunks_for(e.len);
    let ad = file_ad(e.kind, e.file_id, e.generation, idx, last);
    let Opened::Ok(p) = crypto::open(key, &ad, b) else {
        return Err(SdError::Corrupt);
    };
    if i == 0 && u32::from_le_bytes([p[0], p[1], p[2], p[3]]) != e.len {
        return Err(SdError::Corrupt);
    }
    Ok(p)
}

/// A snapshot being written by [`SdStore::step`].
struct Staging {
    kind: u8,
    file_id: u32,
    generation: u32,
    raw: RawFile,
    key: Key,
    /// `len u32 LE | data`.
    stream: Zeroizing<Vec<u8>>,
    next: u32,
    chunks: u32,
    file_len: u32,
}

/// What an unlisted `.EMB` file turned out to be.
enum Class {
    /// Never written past its header (an unused preallocation or a create cut short).
    Unused,
    /// Holds data that does not authenticate under the key its header names (an altered
    /// header, another folder's file, or damage). Kept: it may be ours under another name.
    Foreign,
    /// A journal segment whose first slot authenticates.
    Segment { seg_no: u32 },
    /// A snapshot whose first chunk authenticates. The others were not looked at.
    Snapshot(SnapEntry),
}

/// A walk over the journal, newest first ([`SdStore::newest_begin`]).
#[derive(Debug, Clone)]
pub struct NewestCursor {
    /// The segments left to read, oldest first (the walk takes them from the back).
    segs: Vec<SegPlan>,
    /// The end of the slots still to read in the last segment of `segs`.
    end: u16,
    left: usize,
    read: usize,
}

impl NewestCursor {
    /// Records passed so far.
    pub fn read(&self) -> usize {
        self.read
    }
}

/// A snapshot read in steps ([`SdStore::snapshot_begin`]).
#[derive(Debug, Clone, Copy)]
pub struct SnapCursor {
    e: Option<SnapEntry>,
    next: u32,
    left: u32,
}

impl SnapCursor {
    /// Whether the card has a committed snapshot of this kind.
    pub fn exists(&self) -> bool {
        self.e.is_some()
    }

    /// The snapshot's length in bytes (0 without one).
    pub fn len(&self) -> usize {
        self.e.map_or(0, |e| e.len as usize)
    }

    /// The snapshot's generation: each one that is written to a card gets a higher one.
    pub fn generation(&self) -> Option<u32> {
        self.e.map(|e| e.generation)
    }

    /// Whether the snapshot is empty (or there is none).
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// The encrypted store on one card, for one identity.
///
/// Created by [`SdStore::open`]. Card errors leave it in an unknown state: drop it (or
/// [`close`](SdStore::close) it), re-probe the card and open again.
pub struct SdStore<D: BlockDevice, R: CryptoRng> {
    pub(crate) io: Io<Metered<D>>,
    pub(crate) rng: R,
    pub(crate) dek: Key,
    man_key: Key,
    card_id: [u8; 16],
    /// This identity's folder name in `EMBER/` (8 hex digits).
    dir_name: [u8; 8],
    cfg: StoreConfig,
    man: Manifest,
    /// Which manifest file holds `man` (0 = A, 1 = B).
    active: Option<u8>,
    man_files: [Option<(RawFile, u32)>; 2],
    min_counter: u64,
    held: bool,
    open: Option<SegFile>,
    next: Option<SegFile>,
    staging: Option<Staging>,
    /// [`SdStore::with_room`] runs its write a second time if it can make room: a snapshot that
    /// finds the card full stays staged for that.
    second_try: bool,
    pending_deletes: Vec<u32>,
    max_seg_no: u32,
    max_gen: [u32; 2],
    export_active: bool,
    /// The message count in progress ([`SdStore::recount_step`]): the segment's file id, the
    /// next slot to look at and the messages counted before it.
    recount: Option<(u32, u16, u16)>,
}

impl<D: BlockDevice, R: CryptoRng> fmt::Debug for SdStore<D, R> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SdStore")
            .field("counter", &self.man.counter)
            .field("segments", &self.man.segs.len())
            .field("held", &self.held)
            .finish_non_exhaustive()
    }
}

const MAN_NAMES: [&[u8]; 2] = [b"MANIFA.BIN", b"MANIFB.BIN"];

impl<D: BlockDevice, R: CryptoRng> SdStore<D, R> {
    /// Opens (or with `create`, creates) this identity's folder on the card and recovers it.
    ///
    /// `root` is the role's SD root key. `rng` is the key-grade RNG every nonce, key and file id
    /// comes from. `min_counter` maps the folder's card id to the lowest manifest counter the
    /// node has seen committed on that card (0 when unknown); a lower counter on the card is
    /// reported as `rolled_back` and holds the store read-only.
    ///
    /// Before `create`, use [`RoomSearch`](crate::RoomSearch): to find room on a large and almost full card can take
    /// longer than one open may, which then ends with [`OpenError::Fs`].
    pub fn open(
        dev: D,
        root: Zeroizing<[u8; 32]>,
        rng: R,
        create: bool,
        min_counter: &mut dyn FnMut(&[u8; 16]) -> u64,
    ) -> Result<(Self, OpenReport), OpenError>
    where
        D: Clock,
    {
        Self::open_with(dev, root, rng, create, min_counter, StoreConfig::default())
    }

    /// [`open`](Self::open) with a non-default [`StoreConfig`] (tests).
    pub fn open_with(
        dev: D,
        root: Zeroizing<[u8; 32]>,
        rng: R,
        create: bool,
        min_counter: &mut dyn FnMut(&[u8; 16]) -> u64,
        cfg: StoreConfig,
    ) -> Result<(Self, OpenReport), OpenError>
    where
        D: Clock,
    {
        let dev = Metered::new(dev);
        dev.limit(OPEN_BLOCKS, OPEN_US);
        let meter = dev.meter.clone();
        let r = Self::open_metered(dev, root, rng, create, min_counter, cfg);
        if r.is_err() && meter.is_spent() {
            // Not a failure of the card: the next try would end here too.
            return Err(OpenError::Fs);
        }
        meter.lift();
        r
    }

    /// Everything is read before the first write (but for the FSInfo sector, whose free count every
    /// open marks as unknown, and what `create` makes), and that only begins with enough left of the
    /// limits. So an open that they end has changed nothing, with one exception: to find a cluster for
    /// a lost header copy or manifest can take long on a large and almost full card. No good
    /// copy is lost by that, and the next open repairs the rest.
    fn open_metered(
        dev: Metered<D>,
        root: Zeroizing<[u8; 32]>,
        mut rng: R,
        create: bool,
        min_counter: &mut dyn FnMut(&[u8; 16]) -> u64,
        cfg: StoreConfig,
    ) -> Result<(Self, OpenReport), OpenError> {
        if cfg.segment_slots == 0 || cfg.segment_slots > SEGMENT_SLOTS {
            return Err(OpenError::Fs);
        }
        let geom = match fat::read_geom(&dev) {
            Ok(g) => g,
            Err(GeomError::Device(_)) => return Err(OpenError::Card),
            Err(GeomError::NotFat) => return Err(OpenError::NotFat),
        };
        let alloc_at = fat::invalidate_fsinfo_count(&dev, &geom).map_err(|_| OpenError::Card)?;
        let vm: Vm<Metered<D>> = VolumeManager::new_with_limits(dev, FixedTime, 5000);
        let vol = vm.open_raw_volume(VolumeIdx(0)).map_err(|e| match e {
            embedded_sdmmc::Error::DeviceError(_) => OpenError::Card,
            _ => OpenError::NotFat,
        })?;
        let root_dir = vm.open_root_dir(vol).map_err(|e| open_err(sd_err(e)))?;
        let mut report = OpenReport::default();

        // EMBER/
        let ember = match vm.open_dir(root_dir, "EMBER") {
            Ok(d) => d,
            Err(embedded_sdmmc::Error::NotFound) if create => {
                vm.make_dir_in_dir(root_dir, "EMBER")
                    .map_err(|e| open_err(sd_err(e)))?;
                vm.open_dir(root_dir, "EMBER")
                    .map_err(|e| open_err(sd_err(e)))?
            }
            Err(embedded_sdmmc::Error::NotFound) => return Err(OpenError::NoFolder),
            Err(e) => return Err(open_err(sd_err(e))),
        };
        let did = hex8(u32::from_be_bytes(keys::dir_id(&root)));
        let mut others = 0u32;
        let mut has_readme = false;
        vm.iterate_dir(ember, |e| {
            if e.attributes.is_directory()
                && e.name.extension().is_empty()
                && parse_hex8(e.name.base_name()).is_some()
                && e.name.base_name() != did
            {
                others += 1;
            }
            if e.name.base_name() == b"README" && e.name.extension() == b"TXT" {
                has_readme = true;
            }
            ControlFlow::Continue(())
        })
        .map_err(|e| open_err(sd_err(e)))?;
        report.other_ids = others.min(255) as u8;

        let dir = match vm.open_dir(ember, as_str(&did)) {
            Ok(d) => d,
            Err(embedded_sdmmc::Error::NotFound) if create => {
                vm.make_dir_in_dir(ember, as_str(&did))
                    .map_err(|e| open_err(sd_err(e)))?;
                report.created = true;
                vm.open_dir(ember, as_str(&did))
                    .map_err(|e| open_err(sd_err(e)))?
            }
            Err(embedded_sdmmc::Error::NotFound) => return Err(OpenError::NoFolder),
            Err(e) => return Err(open_err(sd_err(e))),
        };
        let mut io = Io {
            vm,
            vol,
            root: root_dir,
            dir,
            geom,
            free: None,
            scan: None,
            dir_first: 0,
            alloc_at,
        };
        io.dir_first = io.first_cluster(ember, &did).map_err(open_err)?;
        // Before anything walks through the folder: embedded-sdmmc follows a looped chain for as
        // many clusters as the volume has.
        io.dir_len(io.dir_first).map_err(open_err)?;
        if create && !has_readme {
            io.write_file(ember, b"README.TXT", README)
                .map_err(open_err)?;
        }
        io.vm.close_dir(ember).map_err(|e| open_err(sd_err(e)))?;

        // HEADER / HEADER.BAK
        let read_header =
            |io: &Io<Metered<D>>, name: &[u8]| -> Result<Option<Zeroizing<Vec<u8>>>, SdError> {
                match io.open(io.dir, name, Mode::ReadOnly) {
                    Ok(raw) => {
                        let r = io.read_all(raw, HEADER_LEN + 1);
                        io.close(raw)?;
                        r.map(Some)
                    }
                    Err(SdError::Fs) => Ok(None),
                    Err(e) => Err(e),
                }
            };
        let h0 = read_header(&io, b"HEADER").map_err(open_err)?;
        let h1 = read_header(&io, b"HEADER.BAK").map_err(open_err)?;
        let u0 = h0.as_ref().and_then(|h| header::unwrap(&root, h));
        let u1 = h1.as_ref().and_then(|h| header::unwrap(&root, h));
        // The copy to write again, and from what.
        let mut repair: Option<(&[u8], &[u8])> = None;
        let unwrapped = match (u0, u1) {
            (Some(u), other) => {
                if other.is_none() {
                    let good = h0.as_ref().expect("u0 came from h0");
                    repair = Some((b"HEADER.BAK", good));
                }
                u
            }
            (None, Some(u)) => {
                let good = h1.as_ref().expect("u1 came from h1");
                repair = Some((b"HEADER", good));
                u
            }
            (None, None) => {
                // A folder without data (a creation cut short) is safe to start over.
                let mut has_data = false;
                io.vm
                    .iterate_dir(io.dir, |e| {
                        if [&b"EMB"[..], b"AP0", b"AP1"].contains(&e.name.extension())
                            || e.name.base_name().starts_with(b"MANIF")
                        {
                            has_data = true;
                        }
                        ControlFlow::Continue(())
                    })
                    .map_err(|e| open_err(sd_err(e)))?;
                if has_data {
                    return Err(OpenError::HeaderDamaged);
                }
                if !create {
                    return Err(OpenError::NoFolder);
                }
                let (h, u) = header::create(&root, &mut rng);
                io.write_file(io.dir, b"HEADER", &h).map_err(open_err)?;
                io.write_file(io.dir, b"HEADER.BAK", &h).map_err(open_err)?;
                report.created = true;
                u
            }
        };
        drop(root);
        let man_key = keys::manifest_key(&unwrapped.dek);
        let card_id = unwrapped.card_id;
        let min = min_counter(&card_id);
        report.card_id = card_id;

        let mut store = Self {
            io,
            rng,
            dek: unwrapped.dek,
            man_key,
            card_id,
            dir_name: did,
            cfg,
            man: Manifest::default(),
            active: None,
            man_files: [None, None],
            min_counter: min,
            held: false,
            open: None,
            next: None,
            staging: None,
            second_try: false,
            pending_deletes: Vec::new(),
            max_seg_no: 0,
            max_gen: [0, 0],
            export_active: false,
            recount: None,
        };
        store.recover(repair, &mut report).map_err(open_err)?;
        report.counter = store.man.counter;
        Ok((store, report))
    }

    /// Finds the store's data, then writes: `repair` (a header file and its content), a rebuilt
    /// manifest, and the deletion of files that are not needed.
    fn recover(
        &mut self,
        repair: Option<(&[u8], &[u8])>,
        report: &mut OpenReport,
    ) -> Result<(), SdError> {
        let mut found = 0u64;
        let mut best: Option<(u8, Manifest)> = None;
        for (i, name) in MAN_NAMES.iter().enumerate() {
            let raw = match self.io.open(self.io.dir, name, Mode::ReadOnly) {
                Ok(r) => r,
                Err(SdError::Fs) => continue,
                Err(e) => return Err(e),
            };
            let data = self.io.read_all(raw, manifest::MAX_BLOCKS * BLOCK);
            self.io.close(raw)?;
            match Manifest::open(&self.man_key, &self.card_id, &data?) {
                Ok(m) => {
                    found = found.max(m.counter);
                    if best.as_ref().is_none_or(|(_, b)| m.counter > b.counter) {
                        best = Some((i as u8, m));
                    }
                }
                Err(Some(c)) => found = found.max(c),
                Err(None) => {}
            }
        }
        let mut files: Option<Vec<(EmbEntry, Class)>> = None;
        match best {
            Some((i, m)) => {
                self.active = Some(i);
                self.man = m;
                if self.man.counter < self.min_counter {
                    self.held = true;
                    report.rolled_back = true;
                }
            }
            None if report.created => {
                self.man.counter = 0;
                self.commit(self.man.clone())?;
            }
            None => {
                // A rebuilt manifest may list older data than the node last saw (a card put back
                // from an old copy with its manifests removed): with a counter on record, hold it
                // until the user accepts it, as a rollback.
                let hold = self.min_counter > 0;
                let all = self.classify_all()?;
                self.rebuild(found, &all)?;
                files = Some(all);
                report.rebuilt = true;
                if hold {
                    self.held = true;
                    report.rolled_back = true;
                }
            }
        }
        self.max_seg_no = self.man.segs.last().map_or(0, |s| s.seg_no);
        for s in &self.man.snaps {
            let k = usize::from(s.kind - 2);
            self.max_gen[k] = self.max_gen[k].max(s.generation);
        }
        self.open_last_segment(report)?;
        let (others, needless) = self.scan_orphans(files)?;
        report.orphans_kept = others;

        let commit = report.rebuilt && !self.held;
        if !self.begin_writes() {
            // What can wait does.
            return if repair.is_some() || commit {
                Err(SdError::Fs)
            } else {
                Ok(())
            };
        }
        if let Some((name, good)) = repair {
            self.io.write_file(self.io.dir, name, good)?;
        }
        if commit {
            self.commit(self.man.clone())?;
        }
        let removed = self.delete_needless(&needless)?;
        report.orphans_removed = removed;
        report.orphans_kept = others - removed;
        Ok(())
    }

    /// Whether enough is left of the limits of an open to change the card.
    fn begin_writes(&self) -> bool {
        self.io
            .vm
            .device(|d| d.begin_writes(WRITES_BLOCKS, WRITES_US))
    }

    /// Deletes files that no manifest lists. One that the card does not let go stays for the next open,
    /// and so do those after it: a card that takes no writes can still be read, and each try costs three
    /// searches of the folder. Returns how many are gone.
    fn delete_needless(&mut self, files: &[EmbEntry]) -> Result<u16, SdError> {
        let mut removed = 0;
        for f in files {
            match self.delete_one(f)? {
                Some(true) => removed += 1,
                Some(false) => break,
                None => {}
            }
        }
        Ok(removed)
    }

    /// Deletes a file; `Some(false)` when the card failed, or when that would take more than what is
    /// left of the open's limits. `None`: not this one, whose chain of clusters is longer than that of
    /// any file of the store, or lies in too many blocks of the FAT.
    fn delete_one(&mut self, f: &EmbEntry) -> Result<Option<bool>, SdError> {
        let g = self.io.geom;
        let max = g.clusters_for(MAX_SNAPSHOT as u64 * 2) as u32;
        let chain = self
            .io
            .vm
            .device(|d| {
                d.allows_as_before(DELETE_FAT_BLOCKS, WRITES_US)
                    .then(|| fat::chain(d, &g, f.first, max, DELETE_FAT_BLOCKS))
                    .transpose()
            })
            .map_err(|_| SdError::Card)?;
        let fat_blocks = match chain {
            Some(Some((_, n))) => n,
            Some(None) => return Ok(None),
            None => return Ok(Some(false)),
        };
        let cost = delete_cost(fat_blocks);
        // A delete that the limit ends has lost clusters: they are in use, and in no file.
        if !self.io.vm.device(|d| d.allows_as_before(cost, WRITES_US)) {
            return Ok(Some(false));
        }
        self.io
            .delete_if_writable(self.io.dir, &emb_name(f.id))
            .map(Some)
    }

    /// Opens the last listed segment and finds its append point: the first slot at or after
    /// `committed` that is empty or fails (the tail past the last commit may end silently).
    fn open_last_segment(&mut self, report: &mut OpenReport) -> Result<(), SdError> {
        let Some(last) = self.man.segs.last().copied() else {
            return Ok(());
        };
        let raw = match self
            .io
            .open(self.io.dir, &emb_name(last.file_id), Mode::ReadWriteAppend)
        {
            Ok(r) => r,
            Err(SdError::Fs) => {
                report.corrupt = true;
                return Ok(());
            }
            Err(e) => return Err(e),
        };
        let (len, sound) = self.io.backed_len(raw, &emb_name(last.file_id))?;
        let mut seg = SegFile {
            raw,
            seg_no: last.seg_no,
            file_id: last.file_id,
            key: keys::file_key(&self.dek, last.file_id, last.seg_no),
            // Not the size alone: on a damaged card a slot past the chain's end counts as growth,
            // so the free count sees the cluster it takes.
            len,
            append: last.committed,
            msgs: last.msgs,
        };
        let cap = seg.capacity(self.cfg.segment_slots);
        if last.committed > cap {
            report.corrupt = true;
            seg.append = cap;
            // Fewer slots than the manifest counted: which messages are left is not known.
            seg.msgs = None;
        } else {
            if last.committed > 0 && !matches!(self.slot(&seg, last.committed - 1)?, Opened::Ok(_))
            {
                report.corrupt = true;
            }
            while seg.append < cap {
                let Opened::Ok(pt) = self.slot(&seg, seg.append)? else {
                    break;
                };
                // The tail past the last commit counts like appended records.
                if is_msg(&pt)
                    && let Some(m) = seg.msgs.as_mut()
                {
                    *m += 1;
                }
                seg.append += 1;
            }
        }
        if !sound {
            // What is there stays listed and readable, but in a loop a new record would overwrite
            // an older one: the next record starts a new segment.
            report.corrupt = true;
            if let Some(l) = self.man.segs.last_mut() {
                l.committed = seg.append;
                l.msgs = seg.msgs;
            }
            return self.io.close(raw);
        }
        self.open = Some(seg);
        Ok(())
    }

    fn slot(&self, seg: &SegFile, slot: u16) -> Result<Opened, SdError> {
        let idx = u32::from(slot) + 1;
        Ok(match self.io.read_block(seg.raw, idx)? {
            Some(b) => crypto::open(
                &seg.key,
                &file_ad(KIND_SEGMENT, seg.file_id, seg.seg_no, idx, false),
                &b,
            ),
            None => Opened::Empty,
        })
    }

    /// Looks at an unlisted file. Block 0 is plaintext and only names the key to try; nothing
    /// in it counts unless the first data block authenticates under that key. A file without a header
    /// of this store is [`Class::Unused`] only if `look` allows the read that tells; if not, it is
    /// [`Class::Foreign`], as is one whose clusters end before its data.
    /// Only the first data block is read.
    fn classify(&mut self, f: &EmbEntry, look: bool, looks: &mut u16) -> Result<Class, SdError> {
        match self.classify_data(f, look, looks) {
            Err(SdError::Fs) => Ok(Class::Foreign),
            r => r,
        }
    }

    fn classify_data(
        &mut self,
        f: &EmbEntry,
        look: bool,
        looks: &mut u16,
    ) -> Result<Class, SdError> {
        let mut at = ChainPos::new(f.first);
        let empty =
            |b: Option<[u8; BLOCK]>| b.is_none_or(|b| b[..crypto::NONCE].iter().all(|&x| x == 0));
        let header = self.io.read_emb(f, &mut at, 0)?.filter(|h| {
            &h[..4] == FILE_MAGIC
                && h[4] == FILE_VERSION
                && h[6..10] == f.id.to_le_bytes()
                && matches!(h[5], KIND_SEGMENT | 2 | 3)
        });
        let Some(h) = header else {
            // Never written: no first data block, or an empty one.
            if f.size < 2 * BLOCK as u32 {
                return Ok(Class::Unused);
            }
            if !look {
                return Ok(Class::Foreign);
            }
            *looks += 1;
            return Ok(if empty(self.io.read_emb(f, &mut at, 1)?) {
                Class::Unused
            } else {
                Class::Foreign
            });
        };
        let kind = h[5];
        let generation = u32::from_le_bytes([h[10], h[11], h[12], h[13]]);
        let Some(b) = self.io.read_emb(f, &mut at, 1)? else {
            return Ok(Class::Unused);
        };
        let other = if empty(Some(b)) {
            Class::Unused
        } else {
            Class::Foreign
        };
        let key = keys::file_key(&self.dek, f.id, generation);
        if kind == KIND_SEGMENT {
            let ad = file_ad(kind, f.id, generation, 1, false);
            return Ok(match crypto::open(&key, &ad, &b) {
                Opened::Ok(_) => Class::Segment { seg_no: generation },
                _ => other,
            });
        }
        let open = |last| crypto::open(&key, &file_ad(kind, f.id, generation, 1, last), &b);
        let ((Opened::Ok(first), _) | (_, Opened::Ok(first))) = (open(false), open(true)) else {
            return Ok(other);
        };
        let len = u32::from_le_bytes([first[0], first[1], first[2], first[3]]);
        Ok(Class::Snapshot(SnapEntry {
            kind,
            file_id: f.id,
            generation,
            len,
        }))
    }

    /// Every `.EMB` file of the folder with its class, in the order of their ids.
    fn classify_all(&mut self) -> Result<Vec<(EmbEntry, Class)>, SdError> {
        let files = self.io.list_emb()?;
        let mut all = Vec::new();
        reserve(&mut all, files.len())?;
        let mut looks = 0;
        for f in files {
            let look = looks < ORPHANS_LOOKED_AT;
            all.push((f, self.classify(&f, look, &mut looks)?));
        }
        Ok(all)
    }

    /// Whether every chunk of the snapshot `e` in `f` authenticates.
    fn is_complete(&mut self, f: &EmbEntry, e: &SnapEntry) -> Result<bool, SdError> {
        if e.len as usize > MAX_SNAPSHOT {
            return Ok(false);
        }
        let key = keys::file_key(&self.dek, e.file_id, e.generation);
        let mut left = chunks_for(e.len);
        self.io.read_run(f, 1, &mut |idx, b| {
            let ok = open_chunk(e, &key, idx - 1, b).is_ok();
            left -= u32::from(ok);
            ok && left > 0
        })?;
        Ok(left == 0)
    }

    /// The slots in use of the segment in `f`, whose first one is.
    fn used_slots(&mut self, f: &EmbEntry, seg_no: u32) -> Result<u16, SdError> {
        let key = keys::file_key(&self.dek, f.id, seg_no);
        let mut slots = 1;
        let most = self.cfg.segment_slots;
        self.io.read_run(f, 2, &mut |idx, b| {
            let ad = file_ad(KIND_SEGMENT, f.id, seg_no, idx, false);
            let used = slots < most && matches!(crypto::open(&key, &ad, b), Opened::Ok(_));
            slots += u16::from(used);
            used
        })?;
        Ok(slots)
    }

    /// Reads and authenticates chunk `i` of a snapshot.
    fn snap_chunk(
        &self,
        raw: RawFile,
        e: &SnapEntry,
        key: &Key,
        i: u32,
    ) -> Result<Zeroizing<[u8; PAYLOAD]>, SdError> {
        let b = self.io.read_block(raw, i + 1)?.ok_or(SdError::Corrupt)?;
        open_chunk(e, key, i, &b)
    }

    /// Both manifests failed: puts the segments among `files` whose first slot authenticates (in
    /// seg_no order) and the newest fully authentic snapshot of each kind into the manifest. The
    /// caller commits it, or holds it: [`accept_rollback`](Self::accept_rollback) commits it then.
    ///
    /// A new segment is only begun when the one before it is full, so just the last one is read slot by
    /// slot. If another one lacks records at its end, the card is damaged, and the reader says so.
    fn rebuild(&mut self, found: u64, files: &[(EmbEntry, Class)]) -> Result<(), SdError> {
        let mut segs: Vec<SegEntry> = Vec::new();
        let mut found_snaps: Vec<(SnapEntry, usize)> = Vec::new();
        for (i, (f, class)) in files.iter().enumerate() {
            match class {
                Class::Segment { seg_no } => {
                    reserve(&mut segs, 1)?;
                    let slots = (f.size / BLOCK as u32).saturating_sub(1);
                    segs.push(SegEntry {
                        seg_no: *seg_no,
                        file_id: f.id,
                        // At most `u16::MAX`, as the number of slots is.
                        committed: slots.min(u32::from(self.cfg.segment_slots)) as u16,
                        // Counted again by `recount_step`.
                        msgs: None,
                    });
                }
                Class::Snapshot(e) => {
                    reserve(&mut found_snaps, 1)?;
                    found_snaps.push((*e, i));
                }
                Class::Unused | Class::Foreign => {}
            }
        }
        crate::small_sort::sort_by_key(&mut segs, |s| (s.seg_no, s.file_id));
        segs.dedup_by_key(|s| s.seg_no);
        if segs.len() > MAX_SEGMENTS {
            segs.drain(..segs.len() - MAX_SEGMENTS);
        }
        if let Some(last) = segs.last_mut()
            && let Ok(i) = files.binary_search_by_key(&last.file_id, |(f, _)| f.id)
        {
            last.committed = self.used_slots(&files[i].0, last.seg_no)?;
        }
        crate::small_sort::sort_by_key(&mut found_snaps, |(e, _)| core::cmp::Reverse(e.generation));
        let mut snaps: Vec<SnapEntry> = Vec::new();
        for (e, i) in found_snaps {
            if snaps.iter().all(|s| s.kind != e.kind) && self.is_complete(&files[i].0, &e)? {
                snaps.push(e);
            }
        }
        self.man = Manifest {
            counter: found,
            segs,
            snaps,
            // The backup time was in the lost manifests.
            last_backup: None,
        };
        Ok(())
    }

    /// Looks at the files no manifest lists: `files` if they were looked at already. Returns how many
    /// there are, and the first [`ORPHANS_REMOVED_MAX`] that can go: ones never written past their
    /// header, and authentic ones the manifest supersedes (older segments, older snapshot
    /// generations). Authentic newer ones, and ones holding data that does not authenticate, are
    /// kept. With a held manifest none can go.
    fn scan_orphans(
        &mut self,
        files: Option<Vec<(EmbEntry, Class)>>,
    ) -> Result<(u16, Vec<EmbEntry>), SdError> {
        let mut listed: Vec<u32> = Vec::new();
        reserve(&mut listed, self.man.segs.len() + self.man.snaps.len())?;
        listed.extend(self.man.segs.iter().map(|s| s.file_id));
        listed.extend(self.man.snaps.iter().map(|s| s.file_id));
        crate::small_sort::sort_by_key(&mut listed, |&id| id);
        let mut others = 0u16;
        let mut needless = Vec::new();
        let mut looks = 0;
        // One of the two is empty. They are not made into one list, which would need its own memory.
        let (known, new) = match files {
            Some(f) => (f, Vec::new()),
            None => (Vec::new(), self.io.list_emb()?),
        };
        let known = known.into_iter().map(|(f, c)| (f, Some(c)));
        for (f, class) in known.chain(new.into_iter().map(|f| (f, None))) {
            if listed.binary_search(&f.id).is_ok() {
                continue;
            }
            others = others.saturating_add(1);
            let more = !self.held && needless.len() < ORPHANS_REMOVED_MAX;
            let class = match class {
                Some(c) => c,
                None => {
                    let look = more && looks < ORPHANS_LOOKED_AT;
                    self.classify(&f, look, &mut looks)?
                }
            };
            let superseded = match class {
                Class::Unused => true,
                Class::Foreign => false,
                Class::Segment { seg_no } => {
                    self.max_seg_no = self.max_seg_no.max(seg_no);
                    self.man.segs.first().is_some_and(|f| seg_no < f.seg_no)
                }
                Class::Snapshot(e) => {
                    let k = usize::from(e.kind - 2);
                    self.max_gen[k] = self.max_gen[k].max(e.generation);
                    self.man
                        .snap(e.kind)
                        .is_some_and(|l| e.generation < l.generation)
                }
            };
            if more && superseded {
                needless.push(f);
            }
        }
        Ok((others, needless))
    }

    /// Writes `m` (with the next counter) to the manifest file not holding the current one.
    fn commit(&mut self, mut m: Manifest) -> Result<(), SdError> {
        m.counter = self.man.counter.max(self.min_counter) + 1;
        let target = match self.active {
            Some(0) => 1,
            _ => 0,
        };
        let bytes = m.seal(&self.man_key, &self.card_id, &mut self.rng);
        let (raw, mut len) = match self.man_files[target] {
            Some(f) => f,
            None => {
                let raw = self
                    .io
                    .open_in_dir(MAN_NAMES[target], Mode::ReadWriteCreateOrAppend)?;
                (raw, self.io.len(raw)?)
            }
        };
        self.man_files[target] = Some((raw, len));
        self.io.write_at(raw, 0, &bytes, &mut len, true)?;
        self.man_files[target] = Some((raw, len));
        self.man = m;
        self.active = Some(target as u8);
        Ok(())
    }

    pub(crate) fn writable(&self) -> Result<(), SdError> {
        if self.held {
            Err(SdError::RollbackPending)
        } else {
            Ok(())
        }
    }

    fn new_file_id(&mut self) -> Result<u32, SdError> {
        loop {
            let id = self.rng.next_u32();
            if id == 0
                || self.man.segs.iter().any(|s| s.file_id == id)
                || self.man.snaps.iter().any(|s| s.file_id == id)
                || self.io.exists(self.io.dir, &emb_name(id))?
            {
                continue;
            }
            return Ok(id);
        }
    }

    /// Creates a file with its plaintext block-0 header.
    fn create_file(&mut self, kind: u8, generation: u32) -> Result<(RawFile, u32, u32), SdError> {
        if self.io.free == Some(0) {
            return Err(SdError::Full);
        }
        let file_id = self.new_file_id()?;
        let raw = self
            .io
            .open_in_dir(&emb_name(file_id), Mode::ReadWriteCreate)?;
        let mut h = [0u8; BLOCK];
        h[..4].copy_from_slice(FILE_MAGIC);
        h[4] = FILE_VERSION;
        h[5] = kind;
        h[6..10].copy_from_slice(&file_id.to_le_bytes());
        h[10..14].copy_from_slice(&generation.to_le_bytes());
        let mut len = 0;
        if let Err(e) = self.io.write_at(raw, 0, &h, &mut len, true) {
            let _ = self.io.close(raw);
            if e == SdError::Full {
                // The empty file would stay until the next open, which deletes it otherwise.
                let _ = self.io.delete(self.io.dir, &emb_name(file_id));
            }
            return Err(e);
        }
        Ok((raw, file_id, len))
    }

    fn create_segment(&mut self) -> Result<SegFile, SdError> {
        let seg_no = self.max_seg_no.checked_add(1).ok_or(SdError::Full)?;
        let (raw, file_id, len) = self.create_file(KIND_SEGMENT, seg_no)?;
        self.max_seg_no = seg_no;
        Ok(SegFile {
            raw,
            seg_no,
            file_id,
            key: keys::file_key(&self.dek, file_id, seg_no),
            len,
            append: 0,
            msgs: Some(0),
        })
    }

    /// Closes the open segment and makes a new one (the next, preallocated one if ready) the
    /// open one, committing the manifest first so no record lands in an unlisted file.
    fn roll(&mut self) -> Result<(), SdError> {
        let new = match self.next.take() {
            Some(s) => s,
            None => self.create_segment()?,
        };
        let mut m = self.man.clone();
        self.sync_last(&mut m);
        m.segs.push(SegEntry {
            seg_no: new.seg_no,
            file_id: new.file_id,
            committed: 0,
            msgs: Some(0),
        });
        let dropped: Vec<u32> = if m.segs.len() > MAX_SEGMENTS {
            m.segs
                .drain(..m.segs.len() - MAX_SEGMENTS)
                .map(|s| s.file_id)
                .collect()
        } else {
            Vec::new()
        };
        if let Err(e) = self.commit(m) {
            self.next = Some(new);
            return Err(e);
        }
        if let Some(o) = self.open.replace(new) {
            self.io.close(o.raw)?;
        }
        self.delete_files(dropped)
    }

    fn delete_files(&mut self, ids: Vec<u32>) -> Result<(), SdError> {
        if self.export_active {
            self.pending_deletes.extend(ids);
            return Ok(());
        }
        for id in ids {
            self.io.delete(self.io.dir, &emb_name(id))?;
        }
        Ok(())
    }

    /// Appends records to the journal, one sealed slot each, written to the card before this
    /// returns. Batches of up to 8 match one [`step`](Self::step) unit.
    pub fn append(&mut self, recs: &[LogRecord]) -> Result<(), SdError> {
        self.writable()?;
        for r in recs {
            if self
                .open
                .as_ref()
                .is_none_or(|o| o.append >= self.cfg.segment_slots)
            {
                self.roll()?;
            }
            let o = self.open.as_mut().expect("roll leaves an open segment");
            let idx = u32::from(o.append) + 1;
            let blk = crypto::seal(
                &o.key,
                &mut self.rng,
                &file_ad(KIND_SEGMENT, o.file_id, o.seg_no, idx, false),
                &r.to_bytes(),
            );
            self.io
                .write_at(o.raw, idx * BLOCK as u32, &blk, &mut o.len, true)?;
            o.append += 1;
            if r.kind == RecordKind::Msg
                && let Some(m) = o.msgs.as_mut()
            {
                *m += 1;
            }
        }
        Ok(())
    }

    /// Whether the next record goes into a slot the open segment's file already has, with a
    /// cluster behind it (a file whose chain is shorter than its size, on a damaged card, counts
    /// only as long as the chain was when the store opened it). Such an
    /// [`append`](Self::append) of one record writes one data block and nothing else: no cluster
    /// is allocated and neither the FAT nor a directory changes, so it may run between the steps
    /// of a free-space count ([`usage_step`](Self::usage_step)), which goes on and stays right.
    pub fn append_in_place(&self) -> bool {
        self.open.as_ref().is_some_and(|o| {
            o.append < self.cfg.segment_slots && (u32::from(o.append) + 2) * BLOCK as u32 <= o.len
        })
    }

    /// Copies the open segment's append point and message count into its entry in `m` (the
    /// last one), for a commit.
    fn sync_last(&self, m: &mut Manifest) {
        if let (Some(o), Some(l)) = (&self.open, m.segs.last_mut())
            && l.file_id == o.file_id
        {
            l.committed = o.append;
            l.msgs = o.msgs;
        }
    }

    /// Does one bounded unit of background work (up to 8 blocks: a snapshot's chunks, a
    /// segment preallocation run, or one deferred deletion). Returns whether more is pending.
    pub fn step(&mut self) -> Result<bool, SdError> {
        if self.held {
            return Ok(false);
        }
        if !self.export_active
            && let Some(id) = self.pending_deletes.pop()
        {
            self.io.delete(self.io.dir, &emb_name(id))?;
            return Ok(self.has_work());
        }
        if self.staging.is_some() {
            self.step_snapshot()?;
            return Ok(self.has_work());
        }
        self.step_prealloc()?;
        Ok(self.has_work())
    }

    fn full_len(&self) -> u32 {
        (u32::from(self.cfg.segment_slots) + 1) * BLOCK as u32
    }

    fn wants_next(&self) -> bool {
        self.open
            .as_ref()
            .is_some_and(|o| u32::from(o.append) * 4 >= u32::from(self.cfg.segment_slots) * 3)
    }

    fn has_work(&self) -> bool {
        if self.held {
            return false;
        }
        let full = self.full_len();
        self.staging.is_some()
            || (!self.export_active && !self.pending_deletes.is_empty())
            || self.open.as_ref().is_some_and(|o| o.len < full)
            || (self.wants_next() && self.next.as_ref().is_none_or(|n| n.len < full))
    }

    fn step_prealloc(&mut self) -> Result<(), SdError> {
        let full = self.full_len();
        let target = if self.open.as_ref().is_some_and(|o| o.len < full) {
            self.open.as_mut()
        } else if self.wants_next() {
            if self.next.is_none() {
                self.next = Some(self.create_segment()?);
                return Ok(());
            }
            self.next.as_mut().filter(|n| n.len < full)
        } else {
            None
        };
        if let Some(s) = target {
            let n = (full - s.len).min(UNIT * BLOCK as u32) as usize;
            let at = s.len;
            self.io
                .write_at(s.raw, at, &vec![0u8; n], &mut s.len, true)?;
        }
        Ok(())
    }

    /// Writes the next chunks of the snapshot. One that does not fit on the card is dropped, and what
    /// was written of it deleted: the one before it stays. If [`with_room`](Self::with_room) is about
    /// to make room, it stays staged instead and goes on from the chunk that did not fit.
    fn step_snapshot(&mut self) -> Result<(), SdError> {
        let r = self.write_snapshot_unit();
        if r == Err(SdError::Full)
            && !(self.second_try && self.can_make_room())
            && let Some(st) = self.staging.take()
        {
            self.io.close(st.raw)?;
            self.io.delete(self.io.dir, &emb_name(st.file_id))?;
        }
        r
    }

    fn write_snapshot_unit(&mut self) -> Result<(), SdError> {
        let st = self.staging.as_mut().expect("checked by the caller");
        let mut done = 0;
        while st.next < st.chunks && done < UNIT {
            let i = st.next as usize;
            let mut pt = Zeroizing::new([0u8; PAYLOAD]);
            let src = &st.stream[i * PAYLOAD..((i + 1) * PAYLOAD).min(st.stream.len())];
            pt[..src.len()].copy_from_slice(src);
            let idx = st.next + 1;
            let blk = crypto::seal(
                &st.key,
                &mut self.rng,
                &file_ad(st.kind, st.file_id, st.generation, idx, idx == st.chunks),
                &pt,
            );
            self.io
                .write_at(st.raw, idx * BLOCK as u32, &blk, &mut st.file_len, false)?;
            st.next += 1;
            done += 1;
        }
        if st.next < st.chunks {
            return Ok(());
        }
        let st = self.staging.take().expect("checked above");
        self.io.close(st.raw)?;
        let mut m = self.man.clone();
        let entry = SnapEntry {
            kind: st.kind,
            file_id: st.file_id,
            generation: st.generation,
            len: (st.stream.len() - 4) as u32,
        };
        let old = match m.snaps.iter_mut().find(|s| s.kind == st.kind) {
            Some(s) => Some(core::mem::replace(s, entry).file_id),
            None => {
                m.snaps.push(entry);
                None
            }
        };
        self.commit(m)?;
        self.delete_files(old.into_iter().collect())
    }

    /// Commits the manifest if records were appended since the last commit and returns the
    /// committed counter (the value to keep off-card for rollback detection).
    pub fn checkpoint(&mut self) -> Result<u64, SdError> {
        self.writable()?;
        let behind = match (&self.open, self.man.segs.last()) {
            (Some(o), Some(l)) => l.file_id == o.file_id && l.committed != o.append,
            _ => false,
        };
        if behind {
            let mut m = self.man.clone();
            self.sync_last(&mut m);
            self.commit(m)?;
        }
        Ok(self.man.counter)
    }

    /// Whether a snapshot is still being written (by [`step`](Self::step)).
    pub fn snapshot_pending(&self) -> bool {
        self.staging.is_some()
    }

    /// The committed manifest counter.
    pub fn counter(&self) -> u64 {
        self.man.counter
    }

    /// The folder's card id.
    pub fn card_id(&self) -> &[u8; 16] {
        &self.card_id
    }

    /// `true` while a rollback waits for [`accept_rollback`](Self::accept_rollback).
    pub fn is_rollback_pending(&self) -> bool {
        self.held
    }

    /// The user accepted an older card: clean up unlisted files as usual and commit with a
    /// counter above the expected one. Returns the new counter.
    pub fn accept_rollback(&mut self) -> Result<u64, SdError> {
        if !self.held {
            return Ok(self.man.counter);
        }
        self.held = false;
        // Under the limits of an open, for the same reason. What they stop is left for the next one.
        let meter = self.io.vm.device(|d| {
            d.limit(OPEN_BLOCKS, OPEN_US);
            d.meter.clone()
        });
        let r = match self.scan_orphans(None) {
            Ok((_, needless)) => self.delete_needless(&needless).map(|_| ()),
            Err(e) => Err(e),
        };
        let spent = meter.is_spent();
        meter.lift();
        if !spent {
            r?;
        }
        let mut m = self.man.clone();
        self.sync_last(&mut m);
        self.commit(m)?;
        Ok(self.man.counter)
    }

    /// Runs `f` on the file `file_id`: a handle the store holds, or a read-only one opened and
    /// closed around it.
    fn with_file<T>(
        &mut self,
        file_id: u32,
        f: impl FnOnce(&Self, RawFile) -> Result<T, SdError>,
    ) -> Result<T, SdError> {
        let held = [self.open.as_ref(), self.next.as_ref()]
            .into_iter()
            .flatten()
            .find(|s| s.file_id == file_id)
            .map(|s| s.raw);
        if let Some(raw) = held {
            return f(self, raw);
        }
        let raw = match self
            .io
            .open(self.io.dir, &emb_name(file_id), Mode::ReadOnly)
        {
            Ok(r) => r,
            Err(SdError::Fs) => return Err(SdError::Corrupt),
            Err(e) => return Err(e),
        };
        let r = f(self, raw);
        let c = self.io.close(raw);
        let v = r?;
        c?;
        Ok(v)
    }

    /// The readable slot count of a listed segment: the append point for the open segment,
    /// `committed` for the others.
    fn seg_end(&self, s: &SegEntry) -> u16 {
        match &self.open {
            Some(o) if o.file_id == s.file_id => o.append,
            _ => s.committed,
        }
    }

    /// Reads records `from..to` of a segment, oldest first. Every slot must authenticate.
    fn read_slots(
        &mut self,
        s: SegPlan,
        from: u16,
        to: u16,
        mut f: impl FnMut(LogRecord),
    ) -> Result<(), SdError> {
        let key = keys::file_key(&self.dek, s.file_id, s.seg_no);
        self.with_file(s.file_id, |st, raw| {
            for slot in from..to {
                let idx = u32::from(slot) + 1;
                let b = st.io.read_block(raw, idx)?.ok_or(SdError::Corrupt)?;
                let Opened::Ok(p) = crypto::open(
                    &key,
                    &file_ad(KIND_SEGMENT, s.file_id, s.seg_no, idx, false),
                    &b,
                ) else {
                    return Err(SdError::Corrupt);
                };
                f(LogRecord::from_bytes(&p).ok_or(SdError::Corrupt)?);
            }
            Ok(())
        })
    }

    /// Calls `f` with up to `max` records, newest first, and returns how many. A committed
    /// slot that is missing or fails to authenticate stops the walk with
    /// [`SdError::Corrupt`] (the records already passed to `f` are genuine). Reads the whole
    /// walk in one call: [`newest_begin`](Self::newest_begin) and
    /// [`newest_step`](Self::newest_step) do it in bounded steps.
    pub fn read_newest(
        &mut self,
        max: usize,
        f: &mut dyn FnMut(&LogRecord),
    ) -> Result<usize, SdError> {
        let mut cur = self.newest_begin(max);
        while self.newest_step(&mut cur, f)? {}
        Ok(cur.read())
    }

    /// Whether `r` is the newest record of the journal. After a failed [`append`](Self::append) and
    /// a new open this tells whether the record is on the card all the same: a write can arrive and
    /// still report an error, and the open recovers such a record. Reads up to 8 slots.
    pub fn is_newest(&mut self, r: &LogRecord) -> Result<bool, SdError> {
        let mut found = false;
        let mut cur = self.newest_begin(1);
        match self.newest_step(&mut cur, &mut |n| found = n == r) {
            // What cannot be read is not taken for this record.
            Ok(_) | Err(SdError::Corrupt) => Ok(found),
            Err(e) => Err(e),
        }
    }

    /// Whether the card still answers: reads one block, always from the card. One that was taken out
    /// and put back does not answer until it is initialised again.
    ///
    /// # Errors
    ///
    /// The card's own error: a card that is still busy with a write is not one that is gone.
    pub fn probe(&self) -> Result<(), D::Error> {
        self.io.vm.device(|d| {
            d.dev.read(
                &mut [embedded_sdmmc::Block::new()],
                embedded_sdmmc::BlockIdx(0),
            )
        })
    }

    /// Starts a walk over up to `max` journal records, newest first, as committed (plus the
    /// records appended since) now. Step it with [`newest_step`](Self::newest_step); do not
    /// delete segments (no [`prune`](Self::prune), no segment roll) until it is done.
    pub fn newest_begin(&self, max: usize) -> NewestCursor {
        let segs: Vec<SegPlan> = self
            .man
            .segs
            .iter()
            .map(|s| SegPlan {
                seg_no: s.seg_no,
                file_id: s.file_id,
                end: self.seg_end(s),
            })
            .collect();
        NewestCursor {
            end: segs.last().map_or(0, |s| s.end),
            segs,
            left: max,
            read: 0,
        }
    }

    /// Reads the next batch of up to 8 records of the walk (one file open) and calls `f` with
    /// each, newest first. Returns whether more may follow. A committed slot that is missing or
    /// fails to authenticate ends the walk with [`SdError::Corrupt`].
    pub fn newest_step(
        &mut self,
        cur: &mut NewestCursor,
        f: &mut dyn FnMut(&LogRecord),
    ) -> Result<bool, SdError> {
        loop {
            if cur.left == 0 {
                cur.segs.clear();
                return Ok(false);
            }
            let Some(&s) = cur.segs.last() else {
                return Ok(false);
            };
            if cur.end == 0 {
                cur.segs.pop();
                cur.end = cur.segs.last().map_or(0, |s| s.end);
                continue;
            }
            let start = cur.end.saturating_sub(EXPORT_BATCH);
            let mut batch: Vec<LogRecord> = Vec::with_capacity(usize::from(EXPORT_BATCH));
            if let Err(e) = self.read_slots(s, start, cur.end, |r| batch.push(r)) {
                cur.segs.clear();
                return Err(e);
            }
            for r in batch.iter().rev().take(cur.left) {
                f(r);
                cur.left -= 1;
                cur.read += 1;
            }
            cur.end = start;
            return Ok(cur.left > 0 && (cur.end > 0 || cur.segs.len() > 1));
        }
    }

    /// Stores a new snapshot of `kind`. The file is written by [`step`](Self::step) (up to 8
    /// chunks per call, the first ones now); the manifest switches to it when the last chunk is
    /// written, and the previous snapshot file is deleted then. A newer `put_snapshot` of the
    /// same kind replaces one still being written.
    pub fn put_snapshot(&mut self, kind: SnapKind, data: &[u8]) -> Result<(), SdError> {
        self.writable()?;
        if data.len() > MAX_SNAPSHOT {
            return Err(SdError::Full);
        }
        let kind = kind.kind();
        if let Some(st) = self.staging.take() {
            if st.kind == kind {
                self.io.close(st.raw)?;
                self.io.delete(self.io.dir, &emb_name(st.file_id))?;
            } else {
                self.staging = Some(st);
                while self.staging.is_some() {
                    self.step_snapshot()?;
                }
            }
        }
        let chunks = chunks_for(data.len() as u32);
        let bytes = (u64::from(chunks) + 1) * BLOCK as u64;
        if (self.io.free).is_some_and(|f| f < self.io.geom.clusters_for(bytes)) {
            return Err(SdError::Full);
        }
        let k = usize::from(kind - 2);
        let generation = self.max_gen[k].checked_add(1).ok_or(SdError::Full)?;
        let (raw, file_id, file_len) = self.create_file(kind, generation)?;
        self.max_gen[k] = generation;
        let mut stream = Zeroizing::new(Vec::with_capacity(data.len() + 4));
        stream.extend_from_slice(&(data.len() as u32).to_le_bytes());
        stream.extend_from_slice(data);
        self.staging = Some(Staging {
            kind,
            file_id,
            generation,
            raw,
            key: keys::file_key(&self.dek, file_id, generation),
            chunks,
            stream,
            next: 0,
            file_len,
        });
        self.step_snapshot()
    }

    /// Calls `f` with the committed snapshot of `kind`, chunk by chunk, in order; `false` when
    /// there is none. On [`SdError::Corrupt`] (a chunk missing, out of place, from another
    /// file, or the snapshot cut short) the bytes already passed are an incomplete prefix:
    /// discard them. Reads it all in one call: [`snapshot_begin`](Self::snapshot_begin) and
    /// [`snapshot_step`](Self::snapshot_step) do it in bounded steps.
    pub fn get_snapshot(
        &mut self,
        kind: SnapKind,
        f: &mut dyn FnMut(&[u8]),
    ) -> Result<bool, SdError> {
        let mut cur = self.snapshot_begin(kind);
        if !cur.exists() {
            return Ok(false);
        }
        while self.snapshot_step(&mut cur, u32::MAX, f)? {}
        Ok(true)
    }

    /// Starts reading the committed snapshot of `kind` in steps (see
    /// [`snapshot_step`](Self::snapshot_step)). Do not write a snapshot of that kind until the
    /// read is done (the switch deletes the file being read).
    pub fn snapshot_begin(&self, kind: SnapKind) -> SnapCursor {
        let e = self.man.snap(kind.kind()).copied();
        SnapCursor {
            left: e.map_or(0, |e| e.len),
            e,
            next: 0,
        }
    }

    /// Reads up to `max_chunks` chunks (472 bytes each, one file open) of the snapshot and calls
    /// `f` with their data, in order. Returns whether more follow. On [`SdError::Corrupt`] the
    /// bytes already passed are an incomplete prefix: discard them.
    pub fn snapshot_step(
        &mut self,
        cur: &mut SnapCursor,
        max_chunks: u32,
        f: &mut dyn FnMut(&[u8]),
    ) -> Result<bool, SdError> {
        let Some(e) = cur.e else {
            return Ok(false);
        };
        let total = chunks_for(e.len);
        if cur.next >= total {
            return Ok(false);
        }
        let to = total.min(cur.next.saturating_add(max_chunks.max(1)));
        let key = keys::file_key(&self.dek, e.file_id, e.generation);
        let (from, mut left) = (cur.next, cur.left as usize);
        let r = self.with_file(e.file_id, |st, raw| {
            for i in from..to {
                let p = st.snap_chunk(raw, &e, &key, i)?;
                let data = if i == 0 { &p[4..] } else { &p[..] };
                let n = data.len().min(left);
                if n > 0 {
                    f(&data[..n]);
                }
                left -= n;
            }
            Ok(())
        });
        if let Err(err) = r {
            cur.next = total;
            return Err(err);
        }
        cur.next = to;
        cur.left = left as u32;
        Ok(to < total)
    }

    /// One bounded part of the free-space count [`usage`](Self::usage) needs: reads up to
    /// `max_blocks` FAT blocks and returns whether the count is complete. Call it until it
    /// returns `true` before `usage` on a large card (a 32 GB card has about 8000 FAT blocks,
    /// which `usage` would otherwise read in one call). A write that may allocate, a manifest
    /// commit or a deletion in between starts the count over, so do none until it is complete;
    /// only appends in place ([`append_in_place`](Self::append_in_place)) leave it alone.
    pub fn usage_step(&mut self, max_blocks: u32) -> Result<bool, SdError> {
        if self.io.free.is_some() {
            return Ok(true);
        }
        let g = self.io.geom;
        let (from, so_far) = self.io.scan.unwrap_or((0, 0));
        let (f, next) = self
            .io
            .vm
            .device(|d| fat::count_free_part(d, &g, from, max_blocks.max(1)))
            .map_err(|_| SdError::Card)?;
        match next {
            Some(n) => {
                self.io.scan = Some((n, so_far + f));
                Ok(false)
            }
            None => {
                self.io.scan = None;
                self.io.free = Some(so_far + f);
                Ok(true)
            }
        }
    }

    /// Card usage. Unless [`usage_step`](Self::usage_step) completed the count, the first call
    /// scans the whole FAT (on a 32 GB card about 8000 block reads); later calls use a count
    /// kept up to date with the store's own writes and deletions.
    pub fn usage(&mut self) -> Result<Usage, SdError> {
        let g = self.io.geom;
        let free = match self.io.free {
            Some(f) => f,
            None => {
                let f = self
                    .io
                    .vm
                    .device(|d| fat::count_free(d, &g))
                    .map_err(|_| SdError::Card)?;
                self.io.free = Some(f);
                self.io.scan = None;
                f
            }
        };
        Ok(Usage {
            total_bytes: u64::from(g.cluster_count) * g.cluster_bytes(),
            free_bytes: free * g.cluster_bytes(),
            journal_bytes: self.man.segs.len() as u64 * u64::from(self.full_len()),
            segments: self.man.segs.len() as u32,
        })
    }

    /// Deletes the oldest journal segments (never the open one) while less than the reserve of
    /// `policy` is free, with one manifest commit. Returns how many it deleted: none when even
    /// all of them would not free the reserve, because then other files fill the card and the
    /// history would go for nothing.
    /// Does nothing while an export runs, and nothing (`Ok(0)`) while the free space is not
    /// counted yet ([`usage_step`](Self::usage_step)): it never starts a full FAT scan.
    pub fn prune(&mut self, policy: Retention) -> Result<u32, SdError> {
        self.writable()?;
        if self.export_active || self.io.free.is_none() {
            return Ok(0);
        }
        let u = self.usage()?;
        if !policy.should_prune(&u) {
            return Ok(0);
        }
        let short = policy.reserve(u.total_bytes) - u.free_bytes;
        let per =
            self.io.geom.clusters_for(u64::from(self.full_len())) * self.io.geom.cluster_bytes();
        let k = usize::try_from(short.div_ceil(per)).unwrap_or(usize::MAX);
        if k >= self.man.segs.len() {
            return Ok(0);
        }
        self.delete_oldest(k)
    }

    /// Runs `write`. If it finds the card full, the oldest journal segment is deleted (never the open
    /// one) and `write` runs once more. `Ok(None)`: the card is full, and there is no old segment
    /// to delete, or one was not enough. The store can go on then. Nothing is deleted either while an
    /// export runs, or while the free space is not counted yet ([`usage_step`](Self::usage_step)).
    pub fn with_room<T>(
        &mut self,
        mut write: impl FnMut(&mut Self) -> Result<T, SdError>,
    ) -> Result<Option<T>, SdError> {
        self.second_try = true;
        let r = write(self);
        self.second_try = false;
        match r {
            Err(SdError::Full) => {}
            r => return r.map(Some),
        }
        if !self.can_make_room() {
            return Ok(None);
        }
        self.delete_oldest(1)?;
        match write(self) {
            Err(SdError::Full) => Ok(None),
            r => r.map(Some),
        }
    }

    /// Whether [`with_room`](Self::with_room) may delete the oldest segment. During an export
    /// deletions wait, so they make no room. Without a count, a card that fails looks like a full
    /// one, and that must not cost the history.
    fn can_make_room(&self) -> bool {
        !self.held && !self.export_active && self.io.free.is_some() && self.man.segs.len() >= 2
    }

    /// Deletes the `k` oldest journal segments (fewer than there are), with one manifest commit.
    fn delete_oldest(&mut self, k: usize) -> Result<u32, SdError> {
        let mut m = self.man.clone();
        let gone: Vec<u32> = m.segs.drain(..k).map(|s| s.file_id).collect();
        self.commit(m)?;
        self.delete_files(gone)?;
        Ok(k as u32)
    }

    /// Starts a backup export of everything committed now. Deletions (snapshot switches,
    /// pruning) wait until [`export_fill`](Self::export_fill) returns 0 or
    /// [`export_end`](Self::export_end) is called.
    pub fn export_begin(&mut self, meta: ExportMeta) -> Export {
        self.export_active = true;
        let segs = self
            .man
            .segs
            .iter()
            .map(|s| SegPlan {
                seg_no: s.seg_no,
                file_id: s.file_id,
                end: self.seg_end(s),
            })
            .collect();
        Export {
            phase: Phase::Meta,
            contacts: self.man.snap(2).copied(),
            channels: self.man.snap(3).copied(),
            segs,
            line: Zeroizing::new(Vec::with_capacity(export::line_capacity(&meta))),
            meta,
            line_at: 0,
            carry: Zeroizing::new(Vec::with_capacity(CARRY_CAP)),
            snap_left: 0,
            skip: 0,
            damaged: 0,
        }
    }

    /// Ends an export early (or after the end); deferred deletions may run again.
    pub fn export_end(&mut self, ex: Export) {
        drop(ex);
        self.export_active = false;
    }

    /// Fills `out` with the next bytes of the JSON Lines stream and returns how many; 0 means
    /// the export is complete (and ends it). Committed data that is missing or fails to
    /// authenticate does not stop it: it is skipped and a `damaged` line says what (see
    /// [`Export::damaged`]). Only card and filesystem errors end it.
    pub fn export_fill(&mut self, ex: &mut Export, out: &mut [u8]) -> Result<usize, SdError> {
        let mut w = 0;
        while w < out.len() {
            if ex.line_at < ex.line.len() {
                let n = (ex.line.len() - ex.line_at).min(out.len() - w);
                out[w..w + n].copy_from_slice(&ex.line[ex.line_at..ex.line_at + n]);
                ex.line_at += n;
                w += n;
                continue;
            }
            ex.line.clear();
            ex.line_at = 0;
            if !self.next_lines(ex)? {
                break;
            }
        }
        if w == 0 {
            self.export_active = false;
        }
        Ok(w)
    }

    /// Adds at least one line to `ex.line`, or returns `false` at the end.
    fn next_lines(&mut self, ex: &mut Export) -> Result<bool, SdError> {
        loop {
            match ex.phase {
                Phase::Meta => {
                    export::meta_line(&ex.meta, &mut ex.line);
                    ex.phase = Phase::Identity;
                    return Ok(true);
                }
                Phase::Identity => {
                    ex.phase = Phase::Contacts { chunk: 0 };
                    ex.carry.clear();
                    ex.snap_left = ex.contacts.map_or(0, |e| e.len);
                    if let Some(k) = &ex.meta.identity {
                        export::identity_line(k, &mut ex.line);
                        return Ok(true);
                    }
                }
                Phase::Contacts { chunk } => {
                    if ex.carry.len() >= CONTACT_RECORD_LEN {
                        let rec: Zeroizing<[u8; CONTACT_RECORD_LEN]> = Zeroizing::new(
                            ex.carry[..CONTACT_RECORD_LEN]
                                .try_into()
                                .expect("length checked"),
                        );
                        ex.carry.drain(..CONTACT_RECORD_LEN);
                        export::contact_line(&rec, &mut ex.line);
                        return Ok(true);
                    }
                    match ex.contacts {
                        Some(e) if chunk < chunks_for(e.len) => {
                            let (next, damaged) =
                                self.export_chunk(ex, e, chunk, CONTACT_RECORD_LEN, "contacts")?;
                            ex.phase = Phase::Contacts { chunk: next };
                            if damaged {
                                return Ok(true);
                            }
                        }
                        _ => {
                            if !ex.carry.is_empty() {
                                // An authentic snapshot whose length is not whole records.
                                ex.carry.clear();
                                let n = ex.contacts.map_or(0, |e| chunks_for(e.len));
                                export::damaged_line(
                                    "contacts",
                                    None,
                                    n.saturating_sub(1),
                                    n,
                                    &mut ex.line,
                                );
                                ex.damaged += 1;
                                ex.phase = Phase::Channels { chunk: 0 };
                                ex.snap_left = ex.channels.map_or(0, |e| e.len);
                                ex.skip = 0;
                                return Ok(true);
                            }
                            ex.phase = Phase::Channels { chunk: 0 };
                            ex.snap_left = ex.channels.map_or(0, |e| e.len);
                            ex.skip = 0;
                        }
                    }
                }
                Phase::Channels { chunk } => {
                    if ex.carry.len() >= CHANNEL_ENTRY_LEN {
                        let rec: Zeroizing<[u8; CHANNEL_ENTRY_LEN]> = Zeroizing::new(
                            ex.carry[..CHANNEL_ENTRY_LEN]
                                .try_into()
                                .expect("length checked"),
                        );
                        ex.carry.drain(..CHANNEL_ENTRY_LEN);
                        export::channel_line(&rec, &mut ex.line);
                        return Ok(true);
                    }
                    match ex.channels {
                        Some(e) if chunk < chunks_for(e.len) => {
                            let (next, damaged) =
                                self.export_chunk(ex, e, chunk, CHANNEL_ENTRY_LEN, "channels")?;
                            ex.phase = Phase::Channels { chunk: next };
                            if damaged {
                                return Ok(true);
                            }
                        }
                        _ => {
                            if !ex.carry.is_empty() {
                                // An authentic snapshot whose length is not whole records.
                                ex.carry.clear();
                                let n = ex.channels.map_or(0, |e| chunks_for(e.len));
                                export::damaged_line(
                                    "channels",
                                    None,
                                    n.saturating_sub(1),
                                    n,
                                    &mut ex.line,
                                );
                                ex.damaged += 1;
                                ex.phase = Phase::Messages { seg: 0, slot: 0 };
                                ex.snap_left = ex.channels.map_or(0, |e| e.len);
                                ex.skip = 0;
                                return Ok(true);
                            }
                            ex.phase = Phase::Messages { seg: 0, slot: 0 };
                        }
                    }
                }
                Phase::Messages { seg, slot } => {
                    let Some(&s) = ex.segs.get(seg) else {
                        ex.phase = Phase::Done;
                        continue;
                    };
                    if slot >= s.end {
                        ex.phase = Phase::Messages {
                            seg: seg + 1,
                            slot: 0,
                        };
                        continue;
                    }
                    let to = slot.saturating_add(EXPORT_BATCH).min(s.end);
                    let line = &mut ex.line;
                    let mut got = 0u16;
                    match self.read_slots(s, slot, to, |r| {
                        export::record_line(&r, line);
                        got += 1;
                    }) {
                        Ok(()) => ex.phase = Phase::Messages { seg, slot: to },
                        Err(SdError::Corrupt) => {
                            let bad = slot + got;
                            let end = self.damaged_slots(s, bad, to)?;
                            export::damaged_line(
                                "messages",
                                Some(s.seg_no),
                                u32::from(bad),
                                u32::from(end),
                                &mut ex.line,
                            );
                            ex.damaged += 1;
                            ex.phase = Phase::Messages { seg, slot: end };
                        }
                        Err(e) => return Err(e),
                    }
                    return Ok(true);
                }
                Phase::Done => return Ok(false),
            }
        }
    }

    /// Adds chunk `chunk` of snapshot `e` to the carry and returns the next chunk to read, and
    /// whether a `damaged` line was written. A chunk that fails to authenticate is skipped
    /// (with the records it touches); a missing file skips the rest of the snapshot.
    fn export_chunk(
        &mut self,
        ex: &mut Export,
        e: SnapEntry,
        chunk: u32,
        rec_len: usize,
        what: &str,
    ) -> Result<(u32, bool), SdError> {
        let key = keys::file_key(&self.dek, e.file_id, e.generation);
        let room = if chunk == 0 { PAYLOAD - 4 } else { PAYLOAD };
        let n = room.min(ex.snap_left as usize);
        match self.with_file(e.file_id, |st, raw| st.snap_chunk(raw, &e, &key, chunk)) {
            Ok(p) => {
                let data = if chunk == 0 { &p[4..] } else { &p[..] };
                let skip = (ex.skip as usize).min(n);
                ex.skip -= skip as u32;
                ex.carry.extend_from_slice(&data[skip..n]);
                ex.snap_left -= n as u32;
                Ok((chunk + 1, false))
            }
            Err(SdError::Corrupt) => {
                let total = chunks_for(e.len);
                let to = if self.io.exists(self.io.dir, &emb_name(e.file_id))? {
                    chunk + 1
                } else {
                    total
                };
                // The records partly in the carry or in the skipped chunks are lost; the next
                // whole record starts at the first record boundary after them.
                ex.carry.clear();
                let skipped = if to == total {
                    ex.snap_left as usize
                } else {
                    n
                };
                ex.snap_left -= skipped as u32;
                let done = (e.len - ex.snap_left) as usize;
                ex.skip = ((rec_len - done % rec_len) % rec_len) as u32;
                export::damaged_line(what, None, chunk, to, &mut ex.line);
                ex.damaged += 1;
                Ok((to, true))
            }
            Err(err) => Err(err),
        }
    }

    /// The end of the run of unreadable slots of `s` from `from` (which failed), up to `to`;
    /// a missing file is unreadable to its end.
    fn damaged_slots(&mut self, s: SegPlan, from: u16, to: u16) -> Result<u16, SdError> {
        if !self.io.exists(self.io.dir, &emb_name(s.file_id))? {
            return Ok(s.end);
        }
        let mut end = from + 1;
        while end < to {
            match self.read_slots(s, end, end + 1, |_| {}) {
                Ok(()) => break,
                Err(SdError::Corrupt) => end += 1,
                Err(e) => return Err(e),
            }
        }
        Ok(end)
    }

    /// Creates the next backup file, `BACKUPS/BACKUPnn.AGE` at the card root (one above the
    /// highest number present; the lowest free one after 99). The caller writes the
    /// already-encrypted bytes with [`backup_write`](Self::backup_write).
    pub fn backup_create(&mut self) -> Result<BackupFile, SdError> {
        let root = self.io.root;
        let dir = match self.io.vm.open_dir(root, "BACKUPS") {
            Ok(d) => d,
            Err(embedded_sdmmc::Error::NotFound) => {
                self.io
                    .vm
                    .make_dir_in_dir(root, "BACKUPS")
                    .map_err(sd_err)?;
                self.io.restart_scan();
                if let Some(f) = self.io.free.as_mut() {
                    // The new directory's first cluster.
                    *f = f.saturating_sub(1);
                }
                self.io.vm.open_dir(root, "BACKUPS").map_err(sd_err)?
            }
            Err(e) => return Err(sd_err(e)),
        };
        let mut used = [false; 100];
        // The length first: embedded-sdmmc would follow a loop for a long time.
        let first = self.io.first_cluster(root, b"BACKUPS");
        let r = first.and_then(|c| self.io.dir_len(c)).and_then(|_| {
            self.io
                .vm
                .iterate_dir(dir, |e| {
                    if let Some(n) = backup_number(e.name.base_name(), e.name.extension()) {
                        used[usize::from(n)] = true;
                    }
                    ControlFlow::Continue(())
                })
                .map_err(sd_err)
        });
        let pick = r.and_then(|()| {
            let max = (1..100).rev().find(|&i| used[i]).unwrap_or(0);
            if max < 99 {
                Ok((max + 1) as u8)
            } else {
                (1..100)
                    .find(|&i| !used[i])
                    .map(|i| i as u8)
                    .ok_or(SdError::Full)
            }
        });
        let opened = pick.and_then(|n| {
            self.io
                .tracking_dir(first?, |io| {
                    io.open(dir, &backup_name(n), Mode::ReadWriteCreate)
                })
                .map(|raw| (n, raw))
        });
        match opened {
            Ok((number, raw)) => Ok(BackupFile {
                raw,
                dir,
                number,
                len: 0,
            }),
            Err(e) => {
                let _ = self.io.vm.close_dir(dir);
                Err(e)
            }
        }
    }

    /// Appends `data` to a backup file.
    pub fn backup_write(&mut self, f: &mut BackupFile, data: &[u8]) -> Result<(), SdError> {
        let at = f.len;
        self.io.write_at(f.raw, at, data, &mut f.len, false)
    }

    /// Finishes a backup file (writes its directory entry).
    pub fn backup_close(&mut self, f: BackupFile) -> Result<(), SdError> {
        let r = self.io.close(f.raw);
        let d = self.io.vm.close_dir(f.dir).map_err(sd_err);
        r.and(d)
    }

    /// Removes a backup file that failed half way.
    pub fn backup_discard(&mut self, f: BackupFile) -> Result<(), SdError> {
        let c = self.io.close(f.raw);
        let r = c.and_then(|()| self.io.delete(f.dir, &backup_name(f.number)));
        let d = self.io.vm.close_dir(f.dir).map_err(sd_err);
        r.and(d)
    }

    /// Counts the backups on the card (`BACKUPS/BACKUPnn.AGE` at the root; 0 without the
    /// folder). A zero-length backup file (one whose writing was cut by a power loss before
    /// its directory entry was updated) is deleted, if the card takes writes, and not counted.
    pub fn backup_count(&mut self) -> Result<u16, SdError> {
        let root = self.io.root;
        let dir = match self.io.vm.open_dir(root, "BACKUPS") {
            Ok(d) => d,
            Err(embedded_sdmmc::Error::NotFound) => return Ok(0),
            Err(e) => return Err(sd_err(e)),
        };
        let mut count = 0u16;
        let mut empty: Vec<u8> = Vec::new();
        let r = self
            .io
            .vm
            .iterate_dir(dir, |e| {
                if let Some(n) = backup_number(e.name.base_name(), e.name.extension())
                    && !e.attributes.is_directory()
                {
                    if e.size == 0 {
                        empty.push(n);
                    } else {
                        count = count.saturating_add(1);
                    }
                }
                ControlFlow::Continue(())
            })
            .map_err(sd_err);
        let r = r.and_then(|()| {
            empty
                .iter()
                .try_for_each(|&n| self.io.delete_if_writable(dir, &backup_name(n)).map(drop))
        });
        let d = self.io.vm.close_dir(dir).map_err(sd_err);
        r.and(d)?;
        Ok(count)
    }

    /// Deletes backup `number` (`BACKUPS/BACKUPnn.AGE`). Returns `false` when there is no such
    /// file.
    pub fn backup_delete(&mut self, number: u8) -> Result<bool, SdError> {
        if !(1..100).contains(&number) {
            return Ok(false);
        }
        let root = self.io.root;
        let dir = match self.io.vm.open_dir(root, "BACKUPS") {
            Ok(d) => d,
            Err(embedded_sdmmc::Error::NotFound) => return Ok(false),
            Err(e) => return Err(sd_err(e)),
        };
        let name = backup_name(number);
        let r = self
            .io
            .exists(dir, &name)
            .and_then(|found| self.io.delete(dir, &name).map(|()| found));
        let d = self.io.vm.close_dir(dir).map_err(sd_err);
        let found = r?;
        d?;
        Ok(found)
    }

    /// Reads up to `buf.len()` bytes of backup `number` from `offset`; returns how many (0 at
    /// the end). [`SdError::Fs`] when there is no such backup.
    pub fn backup_read(
        &mut self,
        number: u8,
        offset: u32,
        buf: &mut [u8],
    ) -> Result<usize, SdError> {
        if !(1..100).contains(&number) {
            return Err(SdError::Fs);
        }
        let root = self.io.root;
        let dir = self.io.vm.open_dir(root, "BACKUPS").map_err(sd_err)?;
        let r = self
            .io
            .open(dir, &backup_name(number), Mode::ReadOnly)
            .and_then(|raw| {
                let r = (|| {
                    if offset >= self.io.len(raw)? {
                        return Ok(0);
                    }
                    self.io
                        .vm
                        .file_seek_from_start(raw, offset)
                        .map_err(sd_err)?;
                    self.io.vm.read(raw, buf).map_err(sd_err)
                })();
                let c = self.io.close(raw);
                let n = r?;
                c?;
                Ok(n)
            });
        let d = self.io.vm.close_dir(dir).map_err(sd_err);
        let n = r?;
        d?;
        Ok(n)
    }

    /// Does one bounded step of deleting the folders of other identities in `EMBER/`: deletes
    /// one file in the first such folder, or the folder itself once it is empty. Returns how
    /// many such folders remain (0: done). Files outside `EMBER/<8 hex>/` folders are never
    /// touched; a folder that holds a subfolder with files stops the deletion with
    /// [`SdError::Fs`].
    pub fn delete_other_step(&mut self) -> Result<u8, SdError> {
        let root = self.io.root;
        let ember = match self.io.vm.open_dir(root, "EMBER") {
            Ok(d) => d,
            Err(embedded_sdmmc::Error::NotFound) => return Ok(0),
            Err(e) => return Err(sd_err(e)),
        };
        let r = self.delete_other_in(ember);
        let d = self.io.vm.close_dir(ember).map_err(sd_err);
        let left = r?;
        d?;
        Ok(left)
    }

    fn delete_other_in(&mut self, ember: RawDirectory) -> Result<u8, SdError> {
        let own = self.dir_name;
        let mut others = 0u32;
        let mut first: Option<[u8; 8]> = None;
        self.io
            .vm
            .iterate_dir(ember, |e| {
                let b = e.name.base_name();
                if e.attributes.is_directory()
                    && e.name.extension().is_empty()
                    && parse_hex8(b).is_some()
                    && b != own
                {
                    others += 1;
                    if first.is_none() {
                        let mut n = [0u8; 8];
                        n.copy_from_slice(b);
                        first = Some(n);
                    }
                }
                ControlFlow::Continue(())
            })
            .map_err(sd_err)?;
        let Some(name) = first else {
            return Ok(0);
        };
        let others = others.min(255) as u8;
        let dir = self.io.vm.open_dir(ember, as_str(&name)).map_err(sd_err)?;
        // The entry is deleted by the very name the listing gave (lowercase, spaces or bytes
        // from 0x80 on included): a name that went through text could miss it, and a deletion
        // that finds nothing would never end.
        let mut entry: Option<ShortFileName> = None;
        let r = self
            .io
            .vm
            .iterate_dir(dir, |e| {
                let b = e.name.base_name();
                if b == b"." || b == b".." {
                    return ControlFlow::Continue(());
                }
                entry = Some(e.name);
                ControlFlow::Break(())
            })
            .map_err(sd_err)
            .and_then(|()| match entry {
                Some(n) => self.io.delete_sfn(dir, n).map(|()| true),
                None => Ok(false),
            });
        let d = self.io.vm.close_dir(dir).map_err(sd_err);
        let deleted_file = match r {
            // A subfolder with files in it (not ours: identity folders have none).
            Err(SdError::Fs) => return Err(SdError::Fs),
            other => other?,
        };
        d?;
        if deleted_file {
            return Ok(others);
        }
        self.io.delete(ember, &name)?;
        Ok(others - 1)
    }

    /// Message records on the card (committed, plus those appended since the last commit):
    /// delivery and mark-read records are not counted. `None` while a segment's count is not
    /// known (a folder written before the counts were kept, or a rebuilt manifest):
    /// [`recount_step`](Self::recount_step) counts it.
    pub fn message_count(&self) -> Option<u32> {
        self.man.segs.iter().try_fold(0u32, |a, s| {
            let m = match &self.open {
                Some(o) if o.file_id == s.file_id => o.msgs,
                _ => s.msgs,
            };
            m.map(|m| a + u32::from(m))
        })
    }

    /// Counts the message records of a segment whose count is not known, reading at most
    /// `max_slots` slots per call. Returns `true` once every count is known (at once when
    /// none is missing). A slot that does not authenticate counts as no message, and a
    /// listed segment file that is gone as one without messages (the figure is for display).
    /// The counts reach the card with the next manifest commit.
    pub fn recount_step(&mut self, max_slots: u16) -> Result<bool, SdError> {
        let open = self.open.as_ref().map(|o| (o.file_id, o.msgs.is_none()));
        let Some(s) = self
            .man
            .segs
            .iter()
            .find(|s| match open {
                Some((id, unknown)) if id == s.file_id => unknown,
                _ => s.msgs.is_none(),
            })
            .copied()
        else {
            self.recount = None;
            return Ok(true);
        };
        let (from, mut count) = match self.recount {
            Some((id, next, c)) if id == s.file_id => (next, c),
            _ => (0, 0),
        };
        let end = self.seg_end(&s);
        let to = end.min(from.saturating_add(max_slots.max(1)));
        let key = keys::file_key(&self.dek, s.file_id, s.seg_no);
        let found = self.with_file(s.file_id, |st, raw| {
            let mut n = 0u16;
            for slot in from..to {
                let idx = u32::from(slot) + 1;
                let Some(b) = st.io.read_block(raw, idx)? else {
                    break;
                };
                if let Opened::Ok(pt) = crypto::open(
                    &key,
                    &file_ad(KIND_SEGMENT, s.file_id, s.seg_no, idx, false),
                    &b,
                ) && is_msg(&pt)
                {
                    n += 1;
                }
            }
            Ok(n)
        });
        let done = match found {
            Ok(n) => {
                count += n;
                to >= end
            }
            // The file is gone: nothing more to count in it.
            Err(SdError::Corrupt) => true,
            Err(e) => return Err(e),
        };
        if !done {
            self.recount = Some((s.file_id, to, count));
            return Ok(false);
        }
        self.recount = None;
        match self.open.as_mut() {
            Some(o) if o.file_id == s.file_id => o.msgs = Some(count),
            _ => {
                if let Some(e) = self.man.segs.iter_mut().find(|e| e.file_id == s.file_id) {
                    e.msgs = Some(count);
                }
            }
        }
        Ok(self.message_count().is_some())
    }

    /// Unix seconds of the newest backup written from this folder, as the manifest keeps it
    /// (`None`: none yet, or the folder predates the field).
    pub fn last_backup(&self) -> Option<u32> {
        self.man.last_backup
    }

    /// Records the time of a backup just written (`unix_s`, 0 for none) in the manifest and
    /// commits it, with the records appended so far. Returns the committed counter (the value
    /// to keep off-card for rollback detection).
    pub fn set_last_backup(&mut self, unix_s: u32) -> Result<u64, SdError> {
        self.writable()?;
        let mut m = self.man.clone();
        self.sync_last(&mut m);
        m.last_backup = Some(unix_s).filter(|&t| t != 0);
        self.commit(m)?;
        Ok(self.man.counter)
    }

    /// Journal records on the card (committed, plus those appended since the last commit).
    pub fn record_count(&self) -> u32 {
        self.man
            .segs
            .iter()
            .map(|s| u32::from(self.seg_end(s)))
            .sum()
    }

    /// Closes every file and directory and hands the device back (for a re-probe and a new
    /// [`open`](Self::open)). The result says whether the final directory updates reached the
    /// card.
    pub fn close(mut self) -> (D, Result<(), SdError>) {
        let mut r = Ok(());
        let mut keep = |x: Result<(), SdError>| {
            if r.is_ok() {
                r = x;
            }
        };
        if let Some(st) = self.staging.take() {
            keep(self.io.close(st.raw));
        }
        for s in [self.open.take(), self.next.take()].into_iter().flatten() {
            keep(self.io.close(s.raw));
        }
        for (raw, _) in self.man_files.iter_mut().filter_map(Option::take) {
            keep(self.io.close(raw));
        }
        keep(self.io.vm.close_dir(self.io.dir).map_err(sd_err));
        keep(self.io.vm.close_dir(self.io.root).map_err(sd_err));
        keep(self.io.vm.close_volume(self.io.vol).map_err(sd_err));
        let (dev, _) = self.io.vm.free();
        (dev.dev, r)
    }
}
