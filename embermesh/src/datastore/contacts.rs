//! Contacts on flash: ZephCore 1.19.1's chunk files (`ZephyrFsChunks.c`).
//!
//! The list is kept in `/contacts3.000`, `/contacts3.001`, ..., each one filesystem block of
//! whole 152-byte records (the last may be shorter), in the order the table holds them
//! (transient contacts are not stored). A save rewrites only the chunks whose bytes changed,
//! each replaced atomically (`.tmp`, sync, rename), so it needs one free block instead of a
//! second copy of the list. Chunks are written front to back: a save cut by a power loss can
//! leave a record in two chunks, never in none, so a load keeps the first copy of a key (the
//! caller skips a key it already holds).
//!
//! A single `/contacts3` (ZephCore before 1.19.1, upstream MeshCore, an older EmberMesh) is
//! migrated from its tail, one chunk at a time, truncating the file after each: the empty
//! marker `/contacts3.mig` says a migration is under way. Chunks found without a marker are
//! older than `/contacts3` (written before a downgrade) and are discarded.
//!
//! The split layout of earlier EmberMesh development builds (`/contacts3` with 107 slots and
//! `/contacts3.1` to `/contacts3.48` with 26 each) is read as one list, in file order, and
//! migrated the same way; its marker tells itself from ZephCore's by its length (see
//! [`MIG_MARK_OURS`]). Only builds with the feature `contacts-split` (the nRF firmware, which
//! is the only one that ever wrote it) do so; the others treat `/contacts3.N` as unknown files.

use core::fmt::Write as _;

use heapless::String;

use super::{ADV_TYPE_NONE, CONTACT_RECORD_SIZE, CompanionStore, ContactRecord, paths, read_at};
use crate::storage::{RecordSource, SliceSource, Storage, StoreError};

/// Chunks the layout can name: the index has three digits, as ZephCore's `%03u`.
pub const CONTACT_CHUNKS_MAX: u32 = 1000;

/// What an EmberMesh migration of the split development layout writes into
/// [`paths::CONTACTS_MIG`]: four bytes. ZephCore's marker is empty and the development layout's
/// own marker was 11 bytes, so the length alone tells the three apart; the bytes confirm it.
pub const MIG_MARK_OURS: [u8; 4] = *b"EMC1";

/// Blocks that must stay free beside the new file while the old one is held: littlefs
/// copy-on-write commits the directory entry (metadata pair compaction) after the data, and
/// the allocator needs one spare block for it.
pub const LFS_SPARE_BLOCKS: u32 = 1;

/// Whether this build converts the split development layout (feature `contacts-split`). The
/// ESP32-S3 and T-Deck images never wrote it, so they leave the conversion out.
pub const LEGACY_SPLIT: bool = cfg!(feature = "contacts-split");

/// Overflow files of the split development layout: `/contacts3.1` to `/contacts3.48`; none
/// when the build does not convert it.
const LEGACY_OVERFLOW_MAX: usize = if LEGACY_SPLIT { 48 } else { 0 };
/// Files of that layout, the head included.
const LEGACY_FILES: usize = LEGACY_OVERFLOW_MAX + 1;
/// Records per read or write step (a stack buffer of this many).
const BATCH: usize = 4;

/// Path of chunk `idx` of the list: `/contacts3.NNN` (at least three digits).
#[must_use]
pub fn contacts_chunk_path(idx: u32) -> String<24> {
    let mut s = String::new();
    // "/contacts3." is 11 bytes and a u32 at most 10 digits: it always fits.
    let _ = s.push_str(paths::CONTACTS);
    let _ = write!(s, ".{idx:03}");
    s
}

/// Path of file `f` of the split development layout: the head for 0, else `/contacts3.f`.
fn part_path(f: usize) -> String<24> {
    let mut s = String::new();
    let _ = s.push_str(paths::CONTACTS);
    if f > 0 {
        let _ = write!(s, ".{f}");
    }
    s
}

/// `<path>.tmp`, where an interrupted atomic write leaves its copy.
fn tmp_path(path: &str) -> String<32> {
    let mut s = String::new();
    let _ = s.push_str(path);
    let _ = s.push_str(".tmp");
    s
}

/// Whole records in one block (ZephCore: `f_frsize / 152`), the records per chunk.
fn records_per_chunk(block_size: u32) -> Result<u32, StoreError> {
    match block_size / CONTACT_RECORD_SIZE as u32 {
        0 => Err(StoreError::Io),
        k => Ok(k),
    }
}

/// Whether `path` belongs to the contacts files: `/contacts3` itself, or `/contacts3.` and
/// anything after it (a chunk, its `.tmp`, the marker, an overflow file of the development
/// layout). A storage router uses it to keep them all on one volume.
#[must_use]
pub fn is_contacts_path(path: &str) -> bool {
    path.strip_prefix(paths::CONTACTS)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
}

/// The most contacts a save can write on a volume with `free` free blocks of `block_size`
/// bytes, when `held_chunks` chunk files exist. A save replaces one chunk at a time, so
/// besides the chunks it adds it needs one block for the copy and [`LFS_SPARE_BLOCKS`]. Never
/// more than the layout can name.
#[must_use]
pub fn max_saveable_contacts(free: u32, block_size: u32, held_chunks: u32) -> usize {
    let Ok(k) = records_per_chunk(block_size) else {
        return 0;
    };
    let Some(spare) = free.checked_sub(1 + LFS_SPARE_BLOCKS) else {
        return 0;
    };
    let chunks = held_chunks.saturating_add(spare).min(CONTACT_CHUNKS_MAX);
    chunks as usize * k as usize
}

/// What [`CompanionStore::load_contacts`] delivered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ContactsLoad {
    /// Records the callback took.
    pub count: u32,
    /// True if a file ended inside a record (the partial tail is ignored).
    pub truncated: bool,
    /// True if the callback refused a record and the load stopped there (the table is full):
    /// the records after it are on flash and the next save does not keep them.
    pub refused: bool,
}

/// What `/contacts3.mig` holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Marker {
    /// No file.
    Absent,
    /// Empty: ZephCore's marker, a migration of one `/contacts3` is under way.
    Empty,
    /// [`MIG_MARK_OURS`]: a migration of the split development layout is under way.
    Ours,
    /// Anything else (the development layout's own marker): not a migration this firmware
    /// started.
    Other,
}

async fn read_marker<S: Storage>(s: &mut S) -> Result<Marker, StoreError> {
    match s.len(paths::CONTACTS_MIG).await {
        Err(StoreError::NotFound) => Ok(Marker::Absent),
        Err(e) => Err(e),
        Ok(0) => Ok(Marker::Empty),
        Ok(n) if LEGACY_SPLIT && n as usize == MIG_MARK_OURS.len() => {
            let mut b = [0u8; MIG_MARK_OURS.len()];
            let got = read_at(s, paths::CONTACTS_MIG, 0, &mut b).await?;
            Ok(if got == b.len() && b == MIG_MARK_OURS {
                Marker::Ours
            } else {
                Marker::Other
            })
        }
        Ok(_) => Ok(Marker::Other),
    }
}

/// Whether the single `/contacts3` exists. Any answer but the length and
/// [`StoreError::NotFound`] is an error: a failed read is not a file, and taking it for one
/// makes the chunks out of date.
async fn single_file_exists<S: Storage>(s: &mut S) -> Result<bool, StoreError> {
    match s.len(paths::CONTACTS).await {
        Ok(_) => Ok(true),
        Err(StoreError::NotFound) => Ok(false),
        Err(e) => Err(e),
    }
}

/// Removes `path`; a file that is not there is not an error.
async fn remove_if_present<S: Storage>(s: &mut S, path: &str) -> Result<(), StoreError> {
    match s.remove(path).await {
        Ok(()) | Err(StoreError::NotFound) => Ok(()),
        Err(e) => Err(e),
    }
}

/// Removes chunk `from` and every chunk above it up to the first one that is absent, and the
/// `.tmp` of each and of that first absent one (ZephCore's `remove_from`). The chunks go
/// highest first (ZephCore's go lowest first): a power cut then leaves a shorter list, never a
/// gap with chunks behind it that a later save or load could bring back.
async fn remove_chunks_from<S: Storage>(s: &mut S, from: u32) -> Result<(), StoreError> {
    let mut end = from;
    while end < CONTACT_CHUNKS_MAX {
        match s.len(&contacts_chunk_path(end)).await {
            Ok(_) => end += 1,
            Err(StoreError::NotFound) => break,
            Err(e) => return Err(e),
        }
    }
    // `end` is the first absent chunk (or the limit): its `.tmp` goes too.
    for i in (from..=end.min(CONTACT_CHUNKS_MAX - 1)).rev() {
        let path = contacts_chunk_path(i);
        remove_if_present(s, &tmp_path(&path)).await?;
        if i < end {
            s.remove(&path).await?;
        }
    }
    Ok(())
}

/// Whether any overflow file of the split development layout exists.
async fn any_legacy_overflow<S: Storage>(s: &mut S) -> Result<bool, StoreError> {
    if !LEGACY_SPLIT {
        return Ok(false);
    }
    for f in 1..=LEGACY_OVERFLOW_MAX {
        match s.len(&part_path(f)).await {
            Ok(_) => return Ok(true),
            Err(StoreError::NotFound) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(false)
}

/// The files that hold one list that is being, or has yet to be, converted to chunks: only
/// `/contacts3` for a ZephCore file, and for the development layout its overflow files after
/// it. The list is their records in file order.
struct Parts {
    /// Whole records of each file.
    records: [u32; LEGACY_FILES],
    /// Bit `f`: file `f` exists.
    present: u64,
    /// Files that count: 1 or [`LEGACY_FILES`].
    files: usize,
}

impl Parts {
    /// Files that count. A build without `contacts-split` has the one file, which the
    /// compiler sees, so the loops over the files fold away.
    fn files(&self) -> usize {
        if LEGACY_SPLIT { self.files } else { 1 }
    }

    async fn scan<S: Storage>(s: &mut S, files: usize) -> Result<Self, StoreError> {
        let mut p = Self {
            records: [0; LEGACY_FILES],
            present: 0,
            files,
        };
        for f in 0..files {
            match s.len(&part_path(f)).await {
                Ok(n) => {
                    p.records[f] = n / CONTACT_RECORD_SIZE as u32;
                    p.present |= 1 << f;
                }
                Err(StoreError::NotFound) => {}
                Err(e) => return Err(e),
            }
        }
        Ok(p)
    }

    /// Records of the list.
    fn total(&self) -> u32 {
        let t: u64 = self.records[..self.files()]
            .iter()
            .map(|&n| u64::from(n))
            .sum();
        u32::try_from(t).unwrap_or(u32::MAX)
    }

    /// The file holding record `pos` of the list, and its number in that file.
    fn locate(&self, mut pos: u32) -> Option<(usize, u32)> {
        for f in 0..self.files() {
            if self.present & (1 << f) == 0 {
                continue;
            }
            if pos < self.records[f] {
                return Some((f, pos));
            }
            pos -= self.records[f];
        }
        None
    }

    /// Fills `buf` (whole records) with the records of the list from `pos` on.
    async fn read<S: Storage>(
        &self,
        s: &mut S,
        mut pos: u32,
        buf: &mut [u8],
    ) -> Result<(), StoreError> {
        let mut done = 0;
        while done < buf.len() {
            let (f, rec) = self.locate(pos).ok_or(StoreError::Corrupt)?;
            let in_file = (self.records[f] - rec) as usize;
            let n = ((buf.len() - done) / CONTACT_RECORD_SIZE).min(in_file);
            let bytes = n * CONTACT_RECORD_SIZE;
            let off = rec
                .checked_mul(CONTACT_RECORD_SIZE as u32)
                .ok_or(StoreError::Corrupt)?;
            if read_at(s, &part_path(f), off, &mut buf[done..done + bytes]).await? != bytes {
                return Err(StoreError::Corrupt); // the file shrank under us
            }
            done += bytes;
            pos += n as u32;
        }
        Ok(())
    }

    /// Shortens the list to its first `target` records from the end: files that lie wholly
    /// past it are removed (the head is emptied), the file it ends in is truncated. Each step
    /// only takes records off the end, so a cut between two steps leaves a shorter list.
    async fn truncate_to<S: Storage>(&mut self, s: &mut S, target: u32) -> Result<(), StoreError> {
        let mut excess = self.total().saturating_sub(target);
        for f in (0..self.files()).rev() {
            if excess == 0 {
                break;
            }
            if self.present & (1 << f) == 0 {
                continue;
            }
            let c = self.records[f];
            let path = part_path(f);
            if c <= excess {
                if f == 0 {
                    s.truncate(&path, 0).await?;
                } else {
                    remove_if_present(s, &path).await?;
                    self.present &= !(1 << f);
                }
                self.records[f] = 0;
                excess -= c;
            } else {
                let keep = (c - excess)
                    .checked_mul(CONTACT_RECORD_SIZE as u32)
                    .ok_or(StoreError::Corrupt)?;
                s.truncate(&path, keep).await?;
                self.records[f] = c - excess;
                excess = 0;
            }
        }
        Ok(())
    }

    /// Whether `chunk` begins with the records `[from, to)` of the list.
    async fn chunk_holds<S: Storage>(
        &self,
        s: &mut S,
        chunk: &str,
        from: u32,
        to: u32,
    ) -> Result<bool, StoreError> {
        let need = (to - from) as usize * CONTACT_RECORD_SIZE;
        match s.len(chunk).await {
            Err(StoreError::NotFound) => return Ok(false),
            Err(e) => return Err(e),
            // ZephCore always writes a chunk whole, so one of another length is stale. In the
            // split layout, which is taken off the end one file at a time, a chunk that
            // already begins with these records may be longer (see `migrate_inner`).
            Ok(n) if self.files() == 1 && n as usize != need => return Ok(false),
            Ok(n) if (n as usize) < need => return Ok(false),
            Ok(_) => {}
        }
        let (mut a, mut b) = (
            [0u8; BATCH * CONTACT_RECORD_SIZE],
            [0u8; BATCH * CONTACT_RECORD_SIZE],
        );
        let mut done = 0usize;
        while done < need {
            let n = (need - done).min(a.len());
            let off = u32::try_from(done).map_err(|_| StoreError::Corrupt)?;
            self.read(s, from + off / CONTACT_RECORD_SIZE as u32, &mut a[..n])
                .await?;
            if read_at(s, chunk, off, &mut b[..n]).await? != n || a[..n] != b[..n] {
                return Ok(false);
            }
            done += n;
        }
        Ok(true)
    }

    /// Writes the records `[from, to)` of the list as the file `dst`, in place (the file is
    /// not read by anyone until the migration passes it, and a short one is written again).
    async fn copy_to<S: Storage>(
        &self,
        s: &mut S,
        dst: &str,
        from: u32,
        to: u32,
    ) -> Result<(), StoreError> {
        let mut buf = [0u8; BATCH * CONTACT_RECORD_SIZE];
        let mut pos = from;
        while pos < to {
            let n = (to - pos).min(BATCH as u32) as usize;
            let bytes = &mut buf[..n * CONTACT_RECORD_SIZE];
            self.read(s, pos, bytes).await?;
            if pos == from {
                s.write_in_place(dst, &mut SliceSource::new(bytes)).await?;
            } else {
                let off = (pos - from)
                    .checked_mul(CONTACT_RECORD_SIZE as u32)
                    .ok_or(StoreError::Corrupt)?;
                s.write_at(dst, off, bytes).await?;
            }
            pos += n as u32;
        }
        Ok(())
    }
}

/// The next record the table holds that is kept on flash, from table slot `*pos` on.
fn next_saved(
    next: &mut impl FnMut(u32) -> Option<ContactRecord>,
    pos: &mut u32,
) -> Option<ContactRecord> {
    loop {
        let c = next(*pos)?;
        *pos = pos.checked_add(1)?;
        if c.kind != ADV_TYPE_NONE {
            return Some(c);
        }
    }
}

/// Pulls up to `k` records from `next` (from slot `*pos` on) and compares them with the chunk
/// at `path`. Returns how many it pulled and whether the chunk holds exactly those bytes.
async fn chunk_matches<S: Storage>(
    s: &mut S,
    path: &str,
    k: u32,
    next: &mut impl FnMut(u32) -> Option<ContactRecord>,
    pos: &mut u32,
) -> Result<(u32, bool), StoreError> {
    let stored = match s.len(path).await {
        Ok(n) => Some(n),
        Err(StoreError::NotFound) => None,
        Err(e) => return Err(e),
    };
    let mut same = stored.is_some();
    let mut buf = [0u8; BATCH * CONTACT_RECORD_SIZE];
    let mut have = 0usize;
    let mut n = 0u32;
    while n < k {
        let Some(c) = next_saved(next, pos) else {
            break;
        };
        if same {
            let i = n as usize % BATCH;
            if i == 0 {
                // `n < k` and `k * 152 <= block size`: the offset fits.
                let off = n * CONTACT_RECORD_SIZE as u32;
                have = read_at(s, path, off, &mut buf).await? / CONTACT_RECORD_SIZE;
            }
            let at = i * CONTACT_RECORD_SIZE;
            if i >= have || buf[at..at + CONTACT_RECORD_SIZE] != c.to_bytes() {
                same = false;
            }
        }
        n += 1;
    }
    let want = u64::from(n) * CONTACT_RECORD_SIZE as u64;
    if same && stored.map(u64::from) != Some(want) {
        same = false;
    }
    Ok((n, same))
}

/// Delivers the whole records of `path` from record `skip` on. `None` if the file is not
/// there, `Some(false)` if the callback refused a record.
async fn stream_file<S: Storage>(
    s: &mut S,
    path: &str,
    skip: u32,
    on_contact: &mut impl FnMut(ContactRecord) -> bool,
    out: &mut ContactsLoad,
) -> Result<Option<bool>, StoreError> {
    let len = match s.len(path).await {
        Ok(n) => n,
        Err(StoreError::NotFound) => return Ok(None),
        Err(e) => return Err(e),
    };
    let whole = len / CONTACT_RECORD_SIZE as u32;
    out.truncated |= len % CONTACT_RECORD_SIZE as u32 != 0;
    let mut i = skip;
    let mut buf = [0u8; BATCH * CONTACT_RECORD_SIZE];
    while i < whole {
        let n = (whole - i).min(BATCH as u32) as usize;
        // `i < whole`, and `whole * 152 <= len`: the offset fits.
        let off = i * CONTACT_RECORD_SIZE as u32;
        let bytes = &mut buf[..n * CONTACT_RECORD_SIZE];
        if read_at(s, path, off, bytes).await? != bytes.len() {
            return Err(StoreError::Corrupt);
        }
        for rec in bytes.as_chunks::<CONTACT_RECORD_SIZE>().0 {
            if !on_contact(ContactRecord::from_bytes(rec)) {
                out.refused = true;
                return Ok(Some(false));
            }
            out.count += 1;
        }
        i += n as u32;
    }
    Ok(Some(true))
}

impl<S: Storage> CompanionStore<S> {
    /// Records per chunk on the volume that holds the contacts.
    fn chunk_records(&self) -> Result<u32, StoreError> {
        records_per_chunk(self.storage.block_size(paths::CONTACTS))
    }

    /// Converts a single `/contacts3` (or the split development layout) to chunks, finishing
    /// a migration a power cut stopped, and tidies the files a downgrade or an older firmware
    /// left. Run at boot before [`load_contacts`](Self::load_contacts); a save runs the same
    /// conversion first. Nothing to convert is a cheap no-op.
    ///
    /// The rules are ZephCore 1.19.1's `zephcore_chunks_migrate`:
    ///
    /// - With no `/contacts3` the list is the chunks. A marker left by a finished migration is
    ///   removed.
    /// - A `/contacts3` with no marker starts a migration: any chunks are older (written
    ///   before a downgrade) and are removed, then the empty marker is made.
    /// - Then, until the file is empty or the chunk is chunk 0: the chunk holding the last
    ///   record is written from the records that belong in it, and the file is truncated to
    ///   the start of that chunk. A power cut anywhere leaves the file (a head of the list),
    ///   the marker, and the chunks of the tail; a rerun carries on from the file's length.
    /// - At the end the file is removed, then the marker.
    ///
    /// The split development layout is one list of its files in order; its overflow files
    /// are taken off the end like the tail of one file, and removed with the head. Its own
    /// marker (11 bytes, left by a split in progress) is replaced by one this firmware
    /// recognises, [`MIG_MARK_OURS`]. Overflow files left with no `/contacts3` are older than
    /// the chunks and are removed at boot.
    ///
    /// # Errors
    ///
    /// The storage error, or [`StoreError::Io`] if a block is smaller than a record; what was
    /// done so far is kept and resumed later, and no contact is lost.
    pub async fn migrate_contacts(&mut self) -> Result<(), StoreError> {
        self.migrate_inner(true).await
    }

    async fn migrate_inner(&mut self, boot: bool) -> Result<(), StoreError> {
        let k = self.chunk_records()?;
        let s = &mut self.storage;
        let marker = read_marker(s).await?;
        if !single_file_exists(s).await? {
            // No single file: the chunks are the list, and a marker is the leftover of a
            // migration that finished.
            if marker != Marker::Absent {
                remove_if_present(s, paths::CONTACTS_MIG).await?;
            }
            if boot {
                for f in 1..=LEGACY_OVERFLOW_MAX {
                    remove_if_present(s, &part_path(f)).await?;
                }
            }
            return Ok(());
        }
        let layout = LEGACY_SPLIT
            && match marker {
                Marker::Ours => true,
                Marker::Empty => false,
                Marker::Absent | Marker::Other => any_legacy_overflow(s).await?,
            };
        if matches!(marker, Marker::Absent | Marker::Other) {
            // Chunks without a marker are older than `/contacts3`.
            remove_chunks_from(s, 0).await?;
            let mark: &[u8] = if layout { &MIG_MARK_OURS } else { &[] };
            s.write_atomic(paths::CONTACTS_MIG, &mut SliceSource::new(mark))
                .await?;
        }
        let mut parts = Parts::scan(s, if layout { LEGACY_FILES } else { 1 }).await?;
        loop {
            let m = parts.total();
            if m == 0 {
                break;
            }
            let t = (m - 1) / k;
            let from = t * k;
            let path = contacts_chunk_path(t);
            if !parts.chunk_holds(s, &path, from, m).await? {
                parts.copy_to(s, &path, from, m).await?;
            }
            if t == 0 {
                break;
            }
            parts.truncate_to(s, from).await?;
        }
        // Every record is in a chunk. The head goes first: without it the chunks are the list,
        // whatever a power cut leaves of the rest.
        s.remove(paths::CONTACTS).await?;
        if layout {
            for f in 1..LEGACY_FILES {
                if parts.present & (1 << f) != 0 {
                    remove_if_present(s, &part_path(f)).await?;
                }
            }
        }
        remove_if_present(s, paths::CONTACTS_MIG).await
    }

    /// Offers every stored contact to `on_contact`, in list order (`zephcore_chunks_load`),
    /// and stops at the first one it refuses (it returns false: the table is full).
    ///
    /// Reads the chunks from `/contacts3.000` up to the first one that is missing. While a
    /// migration is under way (see [`migrate_contacts`](Self::migrate_contacts)), the single
    /// file is the head of the list and the chunks continue after its records; the records of
    /// the chunk that repeat its tail are skipped. A `/contacts3` with no marker is the whole
    /// list: chunks beside it are older and ignored. A partial trailing record is ignored and
    /// reported.
    ///
    /// After a power cut during a save a record can be in two chunks; the first copy
    /// delivered is the newer one. The caller must skip a key it already holds and return
    /// true.
    ///
    /// # Errors
    ///
    /// A device error while reading.
    pub async fn load_contacts(
        &mut self,
        mut on_contact: impl FnMut(ContactRecord) -> bool,
    ) -> Result<ContactsLoad, StoreError> {
        let k = self.chunk_records()?;
        let s = &mut self.storage;
        let mut out = ContactsLoad::default();
        let (mut first, mut skip) = (0, 0);
        if single_file_exists(s).await? {
            let marker = read_marker(s).await?;
            let layout = LEGACY_SPLIT
                && match marker {
                    Marker::Ours => true,
                    Marker::Empty => false,
                    Marker::Absent | Marker::Other => any_legacy_overflow(s).await?,
                };
            let parts = Parts::scan(s, if layout { LEGACY_FILES } else { 1 }).await?;
            let m = parts.total();
            let mut buf = [0u8; BATCH * CONTACT_RECORD_SIZE];
            let mut pos = 0;
            while pos < m {
                let n = (m - pos).min(BATCH as u32) as usize;
                let bytes = &mut buf[..n * CONTACT_RECORD_SIZE];
                parts.read(s, pos, bytes).await?;
                for rec in bytes.as_chunks::<CONTACT_RECORD_SIZE>().0 {
                    if !on_contact(ContactRecord::from_bytes(rec)) {
                        out.refused = true;
                        return Ok(out);
                    }
                    out.count += 1;
                }
                pos += n as u32;
            }
            for f in 0..parts.files() {
                if parts.present & (1 << f) != 0 {
                    let len = s.len(&part_path(f)).await?;
                    out.truncated |= len % CONTACT_RECORD_SIZE as u32 != 0;
                }
            }
            if !matches!(marker, Marker::Empty | Marker::Ours) {
                return Ok(out);
            }
            first = m / k;
            skip = m % k;
        }
        for idx in first..CONTACT_CHUNKS_MAX {
            let skip = if idx == first { skip } else { 0 };
            match stream_file(
                s,
                &contacts_chunk_path(idx),
                skip,
                &mut on_contact,
                &mut out,
            )
            .await?
            {
                Some(true) => {}
                // A missing chunk ends the list, a refused record stops the load.
                _ => break,
            }
        }
        Ok(out)
    }

    /// Saves the contacts `next(0)`, `next(1)`, ... (table slots, until it returns `None`) as
    /// chunks (`zephcore_chunks_save`). Records of type `ADV_TYPE_NONE` are skipped. Returns
    /// the number of records saved.
    ///
    /// A pending migration runs first. Then the chunks are written in order, each replaced
    /// atomically and only where its bytes differ from what the file holds, and the chunks
    /// past the last one are removed. A power cut part-way can leave a record in two chunks
    /// (the first wins on load) but never in none; changes not yet written are lost (a
    /// removed contact may come back), never a contact saved before.
    ///
    /// # Errors
    ///
    /// The first storage error; the save stops there and the chunks already written stay.
    /// [`StoreError::NoSpace`] if the list needs more chunks than the layout can name.
    pub async fn save_contacts(
        &mut self,
        mut next: impl FnMut(u32) -> Option<ContactRecord>,
    ) -> Result<u32, StoreError> {
        self.migrate_inner(false).await?;
        let k = self.chunk_records()?;
        let s = &mut self.storage;
        let (mut pos, mut total, mut idx) = (0u32, 0u32, 0u32);
        loop {
            if idx >= CONTACT_CHUNKS_MAX {
                return Err(StoreError::NoSpace);
            }
            let path = contacts_chunk_path(idx);
            let start = pos;
            let (n, same) = chunk_matches(s, &path, k, &mut next, &mut pos).await?;
            if n == 0 {
                break;
            }
            if !same {
                let mut p = start;
                let mut left = n;
                let mut src = RecordSource::new(|| {
                    left = left.checked_sub(1)?;
                    next_saved(&mut next, &mut p).map(|c| c.to_bytes())
                });
                s.write_atomic(&path, &mut src).await?;
            }
            total += n;
            idx += 1;
            if n < k {
                break;
            }
        }
        remove_chunks_from(s, idx).await?;
        Ok(total)
    }

    /// How many chunk files the list is in now (the contiguous ones from `/contacts3.000`),
    /// for the room check ([`max_saveable_contacts`]).
    ///
    /// # Errors
    ///
    /// A device error while probing.
    pub async fn contacts_chunk_count(&mut self) -> Result<u32, StoreError> {
        #[cfg(feature = "one-mount-scans")]
        if let Some(n) = self.storage.contacts_chunk_count().await? {
            return Ok(n);
        }
        let mut n = 0;
        while n < CONTACT_CHUNKS_MAX {
            match self.storage.len(&contacts_chunk_path(n)).await {
                Ok(_) => n += 1,
                Err(StoreError::NotFound) => break,
                Err(e) => return Err(e),
            }
        }
        Ok(n)
    }

    /// Removes every contacts file: the chunks, `/contacts3`, the marker and the overflow
    /// files of the development layout (`zephcore_chunks_remove_all`).
    ///
    /// # Errors
    ///
    /// The storage error.
    pub async fn remove_contacts(&mut self) -> Result<(), StoreError> {
        let s = &mut self.storage;
        remove_chunks_from(s, 0).await?;
        remove_if_present(s, paths::CONTACTS).await?;
        remove_if_present(s, paths::CONTACTS_MIG).await?;
        for f in 1..=LEGACY_OVERFLOW_MAX {
            remove_if_present(s, &part_path(f)).await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::vec::Vec;

    use super::*;
    use crate::prefs::BuildDefaults;
    use crate::storage::ram::{RamStorage, block_on};

    /// Room for a 500-record single file and every chunk.
    type Big = RamStorage<40, { 80 * 1024 }>;
    type Store = CompanionStore<Big>;

    const K: usize = 26;
    const REC: usize = CONTACT_RECORD_SIZE;
    const BASE: &str = paths::CONTACTS;
    const MARKER: &str = paths::CONTACTS_MIG;

    /// Runs `f` on a thread with a stack big enough for a few [`Big`] stores.
    fn big_stack<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
        std::thread::Builder::new()
            .stack_size(256 << 20)
            .spawn(f)
            .unwrap()
            .join()
            .unwrap()
    }

    fn store() -> Store {
        CompanionStore::new(Big::new(), BuildDefaults::default())
    }

    /// Contact `i`: a distinct key (the first four bytes), a kind that is never
    /// `ADV_TYPE_NONE`; `rev` changes the rest.
    fn person(i: u32, rev: u8) -> ContactRecord {
        let mut b = [0u8; REC];
        for (k, x) in b.iter_mut().enumerate() {
            *x = (k as u8)
                .wrapping_mul(13)
                .wrapping_add(rev.wrapping_mul(31));
        }
        b[..4].copy_from_slice(&i.to_le_bytes());
        b[64] = 1 + (i % 3) as u8;
        ContactRecord::from_bytes(&b)
    }

    fn people(n: u32, rev: u8) -> Vec<ContactRecord> {
        (0..n).map(|i| person(i, rev)).collect()
    }

    fn bytes(list: &[ContactRecord]) -> Vec<u8> {
        list.iter().flat_map(ContactRecord::to_bytes).collect()
    }

    fn id_of(c: &ContactRecord) -> u32 {
        u32::from_le_bytes([c.pub_key[0], c.pub_key[1], c.pub_key[2], c.pub_key[3]])
    }

    fn save(s: &mut Store, list: &[ContactRecord]) -> Result<u32, StoreError> {
        block_on(s.save_contacts(|i| list.get(i as usize).cloned()))
    }

    /// Loads as the role does: a key already held is skipped, so the first copy wins.
    fn load(s: &mut Store) -> Vec<ContactRecord> {
        let mut got: Vec<ContactRecord> = Vec::new();
        block_on(s.load_contacts(|c| {
            if !got.iter().any(|g| g.pub_key == c.pub_key) {
                got.push(c);
            }
            true
        }))
        .unwrap();
        got
    }

    /// Everything delivered, repeats included.
    fn load_all(s: &mut Store) -> Vec<ContactRecord> {
        let mut got = Vec::new();
        block_on(s.load_contacts(|c| {
            got.push(c);
            true
        }))
        .unwrap();
        got
    }

    fn chunk(i: u32) -> String<24> {
        contacts_chunk_path(i)
    }

    fn file(s: &mut Store, path: &str) -> Option<Vec<u8>> {
        s.storage().get(path).map(<[u8]>::to_vec)
    }

    fn has(s: &mut Store, path: &str) -> bool {
        s.storage().get(path).is_some()
    }

    fn migrate(s: &mut Store) {
        block_on(s.migrate_contacts()).unwrap();
    }

    /// Cuts the power at every mutating operation of `run` on the store `setup` builds, and
    /// checks the volume after each cut with `check` (the cut index, whether `run` finished).
    fn sweep(
        setup: impl Fn() -> Store,
        run: impl Fn(&mut Store) -> Result<(), StoreError>,
        check: impl Fn(&mut Store, u32, bool),
    ) -> u32 {
        let mut s = setup();
        let o0 = s.storage().ops;
        run(&mut s).unwrap();
        let total = s.storage().ops - o0;
        check(&mut s, total, true);
        for k in 0..total {
            let mut s = setup();
            let o0 = s.storage().ops;
            s.storage().cut_at_op = Some(o0 + k);
            assert_eq!(run(&mut s), Err(StoreError::Io), "cut {k}");
            s.storage().cut_at_op = None;
            check(&mut s, k, false);
        }
        total
    }

    // ---- paths, sizes, markers --------------------------------------------------------------

    #[test]
    fn paths_and_chunk_sizes_are_zephcores() {
        big_stack(|| {
            assert_eq!(contacts_chunk_path(0).as_str(), "/contacts3.000");
            assert_eq!(contacts_chunk_path(13).as_str(), "/contacts3.013");
            assert_eq!(contacts_chunk_path(999).as_str(), "/contacts3.999");
            assert_eq!(contacts_chunk_path(1000).as_str(), "/contacts3.1000");
            // f_frsize / 152 on every volume this firmware ships (4 KiB blocks).
            assert_eq!(records_per_chunk(4096), Ok(26));
            assert_eq!(records_per_chunk(152), Ok(1));
            assert_eq!(records_per_chunk(151), Err(StoreError::Io));
            assert_eq!(records_per_chunk(0), Err(StoreError::Io));
            assert!(is_contacts_path("/contacts3") && is_contacts_path("/contacts3.mig"));
            assert!(is_contacts_path("/contacts3.007.tmp") && is_contacts_path("/contacts3.12"));
            assert!(!is_contacts_path("/contacts30") && !is_contacts_path("/contacts"));
            assert!(!is_contacts_path("/x/contacts3"));
        });
    }

    #[test]
    fn the_room_guard_counts_the_copy_block_the_spare_and_new_chunks() {
        big_stack(|| {
            assert_eq!(max_saveable_contacts(0, 4096, 5), 0);
            assert_eq!(max_saveable_contacts(1, 4096, 5), 0);
            // Two free blocks: one to replace a chunk, one spare; no growth.
            assert_eq!(max_saveable_contacts(2, 4096, 5), 5 * 26);
            assert_eq!(max_saveable_contacts(3, 4096, 5), 6 * 26);
            assert_eq!(max_saveable_contacts(2, 4096, 0), 0);
            assert_eq!(
                max_saveable_contacts(100, 100, 5),
                0,
                "block smaller than a record"
            );
            assert_eq!(
                max_saveable_contacts(u32::MAX, 4096, u32::MAX),
                CONTACT_CHUNKS_MAX as usize * 26
            );
        });
    }

    // ---- ZephCore's tests (tests/unit/fs_chunks_tests.cpp), on this layer ------------------

    /// UNIT-CHUNK-002: 350 migrated contacts keep their order; a later change survives.
    #[test]
    fn zc_migrate_then_change() {
        big_stack(|| {
            let mut s = store();
            let mut l = people(350, 0);
            s.storage().put(BASE, &bytes(&l)).unwrap();
            migrate(&mut s);
            assert!(!has(&mut s, BASE) && !has(&mut s, MARKER));
            for i in 0..13 {
                assert_eq!(file(&mut s, &chunk(i)).unwrap().len(), K * REC);
            }
            assert_eq!(file(&mut s, &chunk(13)).unwrap().len(), 12 * REC);
            assert!(!has(&mut s, &chunk(14)));
            assert_eq!(load_all(&mut s), l);
            l[100] = person(100, 9);
            assert_eq!(save(&mut s, &l), Ok(350));
            assert_eq!(load_all(&mut s), l);
        });
    }

    /// One failed look at `/contacts3` is not a `/contacts3`: the conversion stops before it
    /// deletes a chunk or writes the marker, at boot and in the one a save runs first.
    #[test]
    fn one_failed_look_at_the_single_file_deletes_nothing() {
        big_stack(|| {
            for boot in [true, false] {
                let mut s = store();
                let l = people(350, 0);
                assert_eq!(save(&mut s, &l), Ok(350));
                let ops = s.storage().ops;
                s.storage().fail_len_once = Some(BASE);
                let r = if boot {
                    block_on(s.migrate_contacts())
                } else {
                    save(&mut s, &l[..340]).map(|_| ())
                };
                assert_eq!(r, Err(StoreError::Io), "boot {boot}");
                assert_eq!(s.storage().ops, ops, "boot {boot}: flash was touched");
                assert_eq!(load_all(&mut s), l, "boot {boot}");
            }
        });
    }

    /// The same in a load: an error, not an empty list that the next save would store.
    #[test]
    fn one_failed_look_at_the_single_file_fails_the_load() {
        big_stack(|| {
            let mut s = store();
            let l = people(350, 0);
            assert_eq!(save(&mut s, &l), Ok(350));
            s.storage().fail_len_once = Some(BASE);
            let r = block_on(s.load_contacts(|_| true));
            assert_eq!(r.map(|o| o.count), Err(StoreError::Io));
            assert_eq!(load_all(&mut s), l);
        });
    }

    /// UNIT-CHUNK-003: a save rewrites only the chunks whose bytes changed.
    #[test]
    fn zc_save_writes_changed_only() {
        big_stack(|| {
            let mut s = store();
            let mut l = people(350, 0);
            assert_eq!(save(&mut s, &l), Ok(350));
            assert_eq!(s.storage().writes, 14);
            let w = s.storage().writes;
            assert_eq!(save(&mut s, &l), Ok(350));
            assert_eq!(s.storage().writes, w, "an unchanged list writes nothing");
            l[200] = person(200, 3);
            assert_eq!(save(&mut s, &l), Ok(350));
            assert_eq!(s.storage().writes, w + 1, "one chunk");
            assert_eq!(load_all(&mut s), l);
            // A record added at the end touches the last chunk only; 26 more start a new one.
            l.push(person(350, 0));
            let w = s.storage().writes;
            save(&mut s, &l).unwrap();
            assert_eq!(s.storage().writes, w + 1);
            l.extend((1000..1026).map(|i| person(i, 5)));
            let w = s.storage().writes;
            save(&mut s, &l).unwrap();
            assert_eq!(s.storage().writes, w + 2);
        });
    }

    /// UNIT-CHUNK-004: a power cut anywhere in a migration loses and repeats nothing.
    #[test]
    fn zc_migrate_power_cut_sweep() {
        big_stack(|| {
            let l = people(350, 0);
            let total = sweep(
                || {
                    let mut s = store();
                    s.storage().put(BASE, &bytes(&l)).unwrap();
                    s
                },
                |s| block_on(s.migrate_contacts()),
                |s, k, done| {
                    assert_eq!(load_all(s), l, "cut {k}: load as left");
                    migrate(s);
                    assert_eq!(load_all(s), l, "cut {k}: load after finishing");
                    assert!(!has(s, BASE) && !has(s, MARKER), "cut {k}");
                    assert_eq!(block_on(s.contacts_chunk_count()), Ok(14), "cut {k} {done}");
                },
            );
            assert!(total > 30);
        });
    }

    /// UNIT-CHUNK-005: a power cut in a save after a delete keeps every remaining contact once.
    #[test]
    fn zc_save_power_cut_sweep() {
        big_stack(|| {
            let l = people(350, 0);
            let mut after = l.clone();
            after.remove(3);
            let total = sweep(
                || {
                    let mut s = store();
                    save(&mut s, &l).unwrap();
                    s
                },
                |s| block_on(s.save_contacts(|i| after.get(i as usize).cloned())).map(|_| ()),
                |s, k, _| {
                    let mut got = load(s);
                    // The removed contact may still be there: a cut left it in two chunks (a
                    // later save drops it).
                    if let Some(i) = got.iter().position(|c| id_of(c) == 3) {
                        got.remove(i);
                    }
                    assert_eq!(got, after, "cut {k}");
                    assert_eq!(save(s, &after), Ok(349));
                    assert_eq!(load_all(s), after, "cut {k}: resaved");
                },
            );
            assert!(total >= 13);
        });
    }

    /// The chunk files present are `000` up to some `n` with no gap and none beyond: a cut
    /// never leaves chunks behind a missing one that a later save could bring back.
    fn assert_no_orphans(s: &mut Store, what: &str) {
        let mut seen_gap = false;
        for i in 0..40 {
            let here = has(s, &chunk(i));
            assert!(!(seen_gap && here), "{what}: chunk {i} behind a gap");
            seen_gap |= !here;
        }
    }

    /// A save that grows the list by several chunks, cut at every step.
    #[test]
    fn save_power_cut_sweep_when_the_list_grows() {
        big_stack(|| {
            let old = people(60, 0);
            let new = people(200, 0);
            let total = sweep(
                || {
                    let mut s = store();
                    save(&mut s, &old).unwrap();
                    s
                },
                |s| block_on(s.save_contacts(|i| new.get(i as usize).cloned())).map(|_| ()),
                |s, k, _| {
                    assert_no_orphans(s, &std::format!("grow cut {k}"));
                    let got = load(s);
                    assert!(got.len() >= old.len(), "cut {k}: lost contacts");
                    assert_eq!(got, new[..got.len()].to_vec(), "cut {k}");
                    assert_eq!(save(s, &new), Ok(200));
                    assert_eq!(load_all(s), new, "cut {k}: resaved");
                },
            );
            assert!(total >= 5);
        });
    }

    /// A save that drops several chunks, cut at every step: the list keeps its start, the
    /// chunks past it go highest first.
    #[test]
    fn save_power_cut_sweep_when_the_list_shrinks_by_several_chunks() {
        big_stack(|| {
            let old = people(350, 0);
            let new = people(40, 0);
            let total = sweep(
                || {
                    let mut s = store();
                    save(&mut s, &old).unwrap();
                    s
                },
                |s| block_on(s.save_contacts(|i| new.get(i as usize).cloned())).map(|_| ()),
                |s, k, done| {
                    assert_no_orphans(s, &std::format!("shrink cut {k}"));
                    let got = load_all(s);
                    assert_eq!(got[..new.len()], new[..], "cut {k}: the kept contacts");
                    // What follows is the old tail, nothing else.
                    for (i, c) in got[new.len()..].iter().enumerate() {
                        assert!(old.contains(c), "cut {k}: record {i} is not an old one");
                    }
                    if done {
                        assert_eq!(got.len(), 40);
                    }
                    assert_eq!(save(s, &new), Ok(40));
                    assert_eq!(load_all(s), new, "cut {k}: resaved");
                    assert!(!has(s, &chunk(2)), "cut {k}: stale chunk");
                },
            );
            assert!(total >= 12);
        });
    }

    /// A stale chunk longer than the one a migration writes is not kept (ZephCore writes it
    /// whole).
    #[test]
    fn a_longer_stale_chunk_is_rewritten_by_a_migration() {
        big_stack(|| {
            let mut s = store();
            let l = people(30, 0);
            s.storage().put(BASE, &bytes(&l)).unwrap();
            s.storage().put(MARKER, b"").unwrap();
            // A chunk 1 with the right first four records and extra ones after them.
            s.storage()
                .put(&chunk(1), &bytes(&people(40, 0)[26..]))
                .unwrap();
            migrate(&mut s);
            assert_eq!(file(&mut s, &chunk(1)).unwrap().len(), 4 * REC);
            assert_eq!(load_all(&mut s), l);
        });
    }

    /// UNIT-CHUNK-007: chunks older than a single contacts file are not mixed into it.
    #[test]
    fn zc_stale_chunks_after_a_downgrade_are_discarded() {
        big_stack(|| {
            let mut s = store();
            save(&mut s, &people(60, 1)).unwrap();
            let older = people(30, 2);
            s.storage().put(BASE, &bytes(&older)).unwrap();
            assert_eq!(load_all(&mut s), older, "no marker: the file is the list");
            migrate(&mut s);
            assert_eq!(load_all(&mut s), older);
            assert!(has(&mut s, &chunk(1)) && !has(&mut s, &chunk(2)));
            assert_eq!(file(&mut s, &chunk(1)).unwrap().len(), 4 * REC);
        });
    }

    /// UNIT-CHUNK-008: a shorter list removes the chunks past its end.
    #[test]
    fn zc_shrink_removes_the_chunks_past_the_end() {
        big_stack(|| {
            let mut s = store();
            save(&mut s, &people(350, 0)).unwrap();
            save(&mut s, &people(20, 0)).unwrap();
            assert!(has(&mut s, &chunk(0)) && !has(&mut s, &chunk(1)));
            assert_eq!(load_all(&mut s), people(20, 0));
            assert_eq!(save(&mut s, &[]), Ok(0));
            assert!(!has(&mut s, &chunk(0)));
            assert!(load_all(&mut s).is_empty());
            // A list that fills chunks exactly: no empty chunk after it.
            save(&mut s, &people(52, 0)).unwrap();
            assert!(has(&mut s, &chunk(1)) && !has(&mut s, &chunk(2)));
        });
    }

    // ---- save and load details ---------------------------------------------------------------

    #[test]
    fn transient_contacts_are_not_stored_and_do_not_leave_gaps() {
        big_stack(|| {
            let mut s = store();
            let mut l = people(30, 0);
            l[2].kind = ADV_TYPE_NONE;
            l[10].kind = ADV_TYPE_NONE;
            assert_eq!(save(&mut s, &l), Ok(28));
            let want: Vec<_> = l
                .iter()
                .filter(|c| c.kind != ADV_TYPE_NONE)
                .cloned()
                .collect();
            assert_eq!(file(&mut s, &chunk(0)).unwrap(), bytes(&want[..26]));
            assert_eq!(file(&mut s, &chunk(1)).unwrap(), bytes(&want[26..]));
            assert_eq!(load_all(&mut s), want);
        });
    }

    #[test]
    fn load_stops_at_the_first_refusal_and_reports_it() {
        big_stack(|| {
            let mut s = store();
            save(&mut s, &people(60, 0)).unwrap();
            let mut n = 0;
            let out = block_on(s.load_contacts(|_| {
                n += 1;
                n <= 40
            }))
            .unwrap();
            assert_eq!(n, 41);
            assert_eq!(
                out,
                ContactsLoad {
                    count: 40,
                    truncated: false,
                    refused: true
                }
            );
            let out = block_on(s.load_contacts(|_| true)).unwrap();
            assert_eq!((out.count, out.refused), (60, false));
            // An empty volume is an empty list.
            assert_eq!(
                block_on(store().load_contacts(|_| true)),
                Ok(ContactsLoad::default())
            );
        });
    }

    #[test]
    fn a_partial_record_is_ignored_and_reported_and_a_save_rewrites_the_chunk() {
        big_stack(|| {
            let mut s = store();
            let l = people(30, 0);
            save(&mut s, &l).unwrap();
            let mut c1 = file(&mut s, &chunk(1)).unwrap();
            c1.extend_from_slice(&[7; 40]);
            s.storage().put(&chunk(1), &c1).unwrap();
            let out = block_on(s.load_contacts(|_| true)).unwrap();
            assert_eq!((out.count, out.truncated), (30, true));
            let w = s.storage().writes;
            save(&mut s, &l).unwrap();
            assert_eq!(s.storage().writes, w + 1);
            assert_eq!(file(&mut s, &chunk(1)).unwrap().len(), 4 * REC);
        });
    }

    #[test]
    fn a_record_in_two_chunks_loads_once_from_the_earlier_chunk() {
        big_stack(|| {
            let mut s = store();
            let l = people(60, 0);
            save(&mut s, &l).unwrap();
            // The state a cut leaves while contact 0 is removed: chunk 0 already shifted, chunk 1
            // not yet, so contact 26 is at the end of chunk 0 and the start of chunk 1.
            let mut c0 = bytes(&l[1..27]);
            s.storage().put(&chunk(0), &c0).unwrap();
            assert_eq!(load(&mut s), l[1..].to_vec());
            assert_eq!(load_all(&mut s).len(), 26 + 34);
            // The earlier chunk's copy wins.
            c0[25 * REC..].copy_from_slice(&person(26, 7).to_bytes());
            s.storage().put(&chunk(0), &c0).unwrap();
            assert_eq!(load(&mut s)[25], person(26, 7));
        });
    }

    #[test]
    fn a_leftover_tmp_past_the_list_is_removed_by_the_next_save() {
        big_stack(|| {
            let mut s = store();
            let l = people(40, 0);
            save(&mut s, &l).unwrap();
            s.storage().put("/contacts3.002.tmp", b"half").unwrap();
            s.storage().put("/contacts3.003.tmp", b"half").unwrap();
            // As ZephCore's `remove_from`: the temp of the first absent chunk goes, a later one stays.
            save(&mut s, &l).unwrap();
            assert!(!has(&mut s, "/contacts3.002.tmp"));
            assert!(has(&mut s, "/contacts3.003.tmp"));
            assert_eq!(load_all(&mut s), l);
        });
    }

    #[test]
    fn a_gap_ends_the_list() {
        big_stack(|| {
            let mut s = store();
            save(&mut s, &people(80, 0)).unwrap();
            block_on(s.storage().remove(&chunk(1))).unwrap();
            assert_eq!(load_all(&mut s), people(26, 0));
        });
    }

    // ---- migration from a single contacts3 --------------------------------------------------

    #[test]
    fn small_and_empty_single_files_migrate() {
        big_stack(|| {
            for n in [0u32, 1, 25, 26, 27, 52] {
                let mut s = store();
                let l = people(n, 0);
                s.storage().put(BASE, &bytes(&l)).unwrap();
                assert_eq!(load_all(&mut s), l, "{n}: readable before");
                migrate(&mut s);
                assert!(!has(&mut s, BASE) && !has(&mut s, MARKER), "{n}");
                assert_eq!(
                    block_on(s.contacts_chunk_count()),
                    Ok(n.div_ceil(26)),
                    "{n}"
                );
                assert_eq!(load_all(&mut s), l, "{n}");
                // Migrating again changes nothing.
                let w = s.storage().writes;
                migrate(&mut s);
                assert_eq!(s.storage().writes, w);
            }
        });
    }

    #[test]
    fn an_oversize_single_file_migrates() {
        big_stack(|| {
            let mut s = store();
            let l = people(500, 0);
            s.storage().put(BASE, &bytes(&l)).unwrap();
            migrate(&mut s);
            assert_eq!(block_on(s.contacts_chunk_count()), Ok(20));
            assert_eq!(load_all(&mut s), l);
            // The chunks are the file's bytes, split on block boundaries.
            let mut all = Vec::new();
            for i in 0..20 {
                all.extend(file(&mut s, &chunk(i)).unwrap());
            }
            assert_eq!(all, bytes(&l));
        });
    }

    #[test]
    fn a_partial_record_at_the_end_of_a_single_file_is_dropped() {
        big_stack(|| {
            let mut s = store();
            let l = people(30, 0);
            let mut b = bytes(&l);
            b.extend_from_slice(&[9; 77]);
            s.storage().put(BASE, &b).unwrap();
            let out = block_on(s.load_contacts(|_| true)).unwrap();
            assert_eq!((out.count, out.truncated), (30, true));
            migrate(&mut s);
            assert_eq!(load_all(&mut s), l);
        });
    }

    #[test]
    fn an_unfinished_zephcore_migration_is_resumed_and_loads_once_at_every_stop() {
        big_stack(|| {
            // ZephCore 1.19.1 stopped after a chunk was written but before the file was cut,
            // or after the cut: file, marker, chunks of the tail.
            let l = people(100, 0);
            for (head, tail_from) in [(100usize, 3u32), (78, 3), (52, 2)] {
                let mut s = store();
                s.storage().put(BASE, &bytes(&l[..head])).unwrap();
                s.storage().put(MARKER, b"").unwrap();
                for i in tail_from..4 {
                    let lo = i as usize * K;
                    s.storage()
                        .put(&chunk(i), &bytes(&l[lo..(lo + K).min(100)]))
                        .unwrap();
                }
                assert_eq!(load_all(&mut s), l, "head {head}");
                migrate(&mut s);
                assert_eq!(load_all(&mut s), l, "head {head}");
                assert!(!has(&mut s, BASE) && !has(&mut s, MARKER));
            }
        });
    }

    // ---- both present, ZephCore 1.19.1 chunks, the earlier split layout ---------------------

    #[test]
    fn zephcore_chunks_are_read_and_kept_byte_for_byte() {
        big_stack(|| {
            let mut s = store();
            let l = people(70, 0);
            for i in 0..3u32 {
                let lo = i as usize * K;
                s.storage()
                    .put(&chunk(i), &bytes(&l[lo..(lo + K).min(70)]))
                    .unwrap();
            }
            assert_eq!(load_all(&mut s), l);
            migrate(&mut s);
            assert_eq!(load_all(&mut s), l);
            // An unchanged list saves with no write: the files are what ZephCore wrote.
            assert_eq!(save(&mut s, &l), Ok(70));
            assert_eq!(s.storage().writes, 0);
        });
    }

    #[test]
    fn a_single_file_with_chunks_and_no_marker_wins_over_the_chunks() {
        big_stack(|| {
            let mut s = store();
            save(&mut s, &people(100, 1)).unwrap();
            let newer = people(40, 2);
            s.storage().put(BASE, &bytes(&newer)).unwrap();
            // A stale non-empty marker of another firmware is not a migration of ours.
            s.storage().put(MARKER, &[0u8; 11]).unwrap();
            assert_eq!(load_all(&mut s), newer);
            migrate(&mut s);
            assert_eq!(load_all(&mut s), newer);
            assert_eq!(block_on(s.contacts_chunk_count()), Ok(2));
            assert!(!has(&mut s, MARKER) && !has(&mut s, BASE));
        });
    }

    #[test]
    fn a_marker_without_a_single_file_is_removed_and_the_chunks_stay() {
        big_stack(|| {
            let mut s = store();
            save(&mut s, &people(40, 0)).unwrap();
            s.storage().put(MARKER, b"").unwrap();
            migrate(&mut s);
            assert!(!has(&mut s, MARKER));
            assert_eq!(load_all(&mut s), people(40, 0));
        });
    }

    /// The earlier split layout: a 107-record head and 26-record overflow files.
    #[cfg(feature = "contacts-split")]
    fn split_layout(s: &mut Store, l: &[ContactRecord]) {
        s.storage()
            .put(BASE, &bytes(&l[..107.min(l.len())]))
            .unwrap();
        let mut lo = 107;
        let mut j = 1;
        while lo < l.len() {
            let hi = (lo + 26).min(l.len());
            s.storage()
                .put(&std::format!("/contacts3.{j}"), &bytes(&l[lo..hi]))
                .unwrap();
            lo = hi;
            j += 1;
        }
    }

    #[cfg(feature = "contacts-split")]
    #[test]
    fn the_earlier_split_layout_migrates_without_loss_or_repeats() {
        big_stack(|| {
            for n in [50u32, 107, 108, 140, 350] {
                let mut s = store();
                let l = people(n, 0);
                split_layout(&mut s, &l);
                if n > 107 {
                    s.storage().put(MARKER, &[1; 11]).unwrap();
                }
                assert_eq!(load_all(&mut s), l, "{n}: readable before");
                migrate(&mut s);
                assert_eq!(load_all(&mut s), l, "{n}");
                assert_eq!(
                    block_on(s.contacts_chunk_count()),
                    Ok(n.div_ceil(26)),
                    "{n}"
                );
                assert!(!has(&mut s, BASE) && !has(&mut s, MARKER) && !has(&mut s, "/contacts3.1"));
                assert_eq!(save(&mut s, &l), Ok(n));
            }
        });
    }

    #[cfg(feature = "contacts-split")]
    #[test]
    fn the_earlier_split_layout_with_gaps_and_short_files_keeps_every_record() {
        big_stack(|| {
            let mut s = store();
            let l = people(90, 0);
            // A head of 20, overflow files 3 (30 records), 5 (10) and 7 (30): the file order is
            // the list order whatever the numbers.
            s.storage().put(BASE, &bytes(&l[..20])).unwrap();
            s.storage().put("/contacts3.3", &bytes(&l[20..50])).unwrap();
            s.storage().put("/contacts3.5", &bytes(&l[50..60])).unwrap();
            s.storage().put("/contacts3.7", &bytes(&l[60..])).unwrap();
            migrate(&mut s);
            assert_eq!(load_all(&mut s), l);
            assert_eq!(block_on(s.contacts_chunk_count()), Ok(4));
        });
    }

    #[cfg(feature = "contacts-split")]
    #[test]
    fn a_record_in_two_split_files_survives_migration_and_loads_once() {
        big_stack(|| {
            let mut s = store();
            let l = people(120, 0);
            split_layout(&mut s, &l);
            // A cut of the old firmware left the first record of file 1 also at the end of the head.
            let mut head = bytes(&l[..107]);
            head.extend_from_slice(&person(107, 0).to_bytes());
            s.storage().put(BASE, &head).unwrap();
            migrate(&mut s);
            assert_eq!(load(&mut s), l);
            assert_eq!(load_all(&mut s).len(), 121);
        });
    }

    #[cfg(feature = "contacts-split")]
    #[test]
    fn the_earlier_split_layout_power_cut_sweep() {
        big_stack(|| {
            let l = people(150, 0);
            let total = sweep(
                || {
                    let mut s = store();
                    split_layout(&mut s, &l);
                    s.storage().put(MARKER, &[3; 11]).unwrap();
                    s
                },
                |s| block_on(s.migrate_contacts()),
                |s, k, _| {
                    assert_eq!(load_all(s), l, "cut {k}: as left");
                    migrate(s);
                    assert_eq!(load_all(s), l, "cut {k}: finished");
                    assert!(!has(s, BASE) && !has(s, MARKER), "cut {k}");
                    for j in 1..=6 {
                        assert!(!has(s, &std::format!("/contacts3.{j}")), "cut {k} file {j}");
                    }
                    assert_eq!(block_on(s.contacts_chunk_count()), Ok(6), "cut {k}");
                },
            );
            assert!(total > 20);
        });
    }

    #[cfg(feature = "contacts-split")]
    #[test]
    fn overflow_files_without_a_head_are_older_than_the_chunks_and_removed_at_boot() {
        big_stack(|| {
            let mut s = store();
            let l = people(40, 0);
            save(&mut s, &l).unwrap();
            s.storage()
                .put("/contacts3.1", &bytes(&people(26, 9)))
                .unwrap();
            s.storage()
                .put("/contacts3.48", &bytes(&people(2, 9)))
                .unwrap();
            // A save leaves them (it never probes for them); the boot removes them.
            save(&mut s, &l).unwrap();
            assert!(has(&mut s, "/contacts3.1"));
            migrate(&mut s);
            assert!(!has(&mut s, "/contacts3.1") && !has(&mut s, "/contacts3.48"));
            assert_eq!(load_all(&mut s), l);
        });
    }

    #[test]
    fn a_save_finishes_a_pending_migration_first() {
        big_stack(|| {
            let mut s = store();
            let l = people(100, 0);
            s.storage().put(BASE, &bytes(&l)).unwrap();
            let mut after = l.clone();
            after[50] = person(50, 6);
            assert_eq!(save(&mut s, &after), Ok(100));
            assert!(!has(&mut s, BASE) && !has(&mut s, MARKER));
            assert_eq!(load_all(&mut s), after);
        });
    }

    #[test]
    fn markers_are_told_apart_by_length() {
        big_stack(|| {
            let mut s = store();
            let m = |s: &mut Store| block_on(read_marker(s.storage())).unwrap();
            assert_eq!(m(&mut s), Marker::Absent);
            s.storage().put(MARKER, b"").unwrap();
            assert_eq!(m(&mut s), Marker::Empty);
            s.storage().put(MARKER, &MIG_MARK_OURS).unwrap();
            assert_eq!(
                m(&mut s),
                if LEGACY_SPLIT {
                    Marker::Ours
                } else {
                    Marker::Other
                }
            );
            s.storage().put(MARKER, b"EMC2").unwrap();
            assert_eq!(m(&mut s), Marker::Other);
            s.storage().put(MARKER, &[0; 11]).unwrap();
            assert_eq!(m(&mut s), Marker::Other);
            s.storage().put(MARKER, &[1]).unwrap();
            assert_eq!(m(&mut s), Marker::Other);
        });
    }

    #[test]
    fn remove_contacts_removes_everything() {
        big_stack(|| {
            let mut s = store();
            save(&mut s, &people(60, 0)).unwrap();
            s.storage().put(BASE, b"x").unwrap();
            s.storage().put(MARKER, b"").unwrap();
            if LEGACY_SPLIT {
                s.storage().put("/contacts3.2", b"x").unwrap();
            }
            block_on(s.remove_contacts()).unwrap();
            assert_eq!(s.storage().file_count(), 0);
        });
    }

    #[test]
    fn a_failed_write_surfaces_and_the_next_save_recovers() {
        big_stack(|| {
            let mut s = store();
            let l = people(60, 0);
            save(&mut s, &l).unwrap();
            let mut l2 = l.clone();
            l2[40] = person(40, 3);
            s.storage().fail_writes = 1;
            assert_eq!(save(&mut s, &l2), Err(StoreError::Io));
            assert_eq!(load_all(&mut s), l);
            assert_eq!(save(&mut s, &l2), Ok(60));
            assert_eq!(load_all(&mut s), l2);
            s.storage().fail_reads = true;
            assert_eq!(save(&mut s, &l2), Err(StoreError::Io));
        });
    }
}
