//! The files of an extension, all under `/x/`.
//!
//! | File | Holds |
//! |---|---|
//! | `/x/guard` | the guard record, a few bytes the extension counts boots in |
//! | `/x/iGG` | the index of group `GG`: which slot of each section is current, its length and CRC-32 |
//! | `/x/sGGNNa`, `/x/sGGNNb` | the two slots of section `NN` of group `GG` |
//! | `/x/f-<name>` | a plain file |
//! | `/x/off` | the owner switched the extension off (the role's file, not the extension's) |
//!
//! A commit writes each changed section of one group to its unused slot and then replaces the
//! index of the group in one atomic write, so all its sections change together or none does. The
//! groups share nothing: a lost index loses its own group only.
//!
//! Damage is never taken for a first start. The first commit of a group writes an empty index
//! before any slot, so slots without an index mean that the index was lost.

use core::fmt;

use heapless::{String, Vec};
use zeroize::Zeroize;

use crate::storage::{
    DEFAULT_BLOCK_SIZE, FreeBlocks, SliceSource, Storage, StoreError, WriteSource,
};

/// Groups of sections an extension can have; a group number is below this.
pub const GROUPS_MAX: u8 = 8;
/// Sections of one group; a [`Section::id`] is below this.
pub const SECTIONS_MAX: u8 = 16;
/// Longest guard record. A file system keeps so short a file in its directory, where replacing
/// it takes no block (littlefs with the caches of this firmware: up to 64 bytes).
pub const GUARD_MAX: usize = 32;
/// Longest name of a plain file.
pub const FILE_NAME_MAX: usize = 24;
/// Free blocks every write leaves on the volume, so the owner's settings can always be saved.
/// (Replacing the guard record is exempt, see [`ExtStore::write_guard`].)
pub const RESERVE_BLOCKS: u32 = 4;
/// Free blocks a plain file leaves: [`RESERVE_BLOCKS`], and room for a commit of three sections
/// of one block each, also the first one of a group (the new sections, two copies of the index,
/// two blocks of metadata). A larger commit can find too little room; delete plain files then.
pub const FILE_RESERVE_BLOCKS: u32 =
    RESERVE_BLOCKS + COMMIT_BLOCKS + FIRST_INDEX_COPIES as u32 + METADATA_BLOCKS;

/// Blocks of section data that plain files leave room for.
const COMMIT_BLOCKS: u32 = 3;
/// Copies of the index the first commit of a group holds at once: the empty one, and the one that
/// replaces it. Each takes one block.
const FIRST_INDEX_COPIES: usize = 2;
const _: () = assert!(INDEX_LEN <= DEFAULT_BLOCK_SIZE as usize);
/// Blocks a write may take besides its data: creating `/x`, or splitting it once it is full,
/// takes a pair.
const METADATA_BLOCKS: u32 = 2;
/// Tries for a read that fails or gives damaged data: the fault may be in the transfer.
const READ_TRIES: u8 = 3;

const DIR: &str = "/x";
const GUARD: &str = "/x/guard";
/// Its presence means off, whatever it holds.
const OFF: &str = "/x/off";
/// What `Storage::write_atomic` adds to the name of a file while it writes the new content. A
/// power cut can leave such a file.
const TEMP: &str = ".tmp";
/// What the name of a plain file starts with on the volume.
const FILE: &str = "f-";

/// Longest name the store gives a file: `f-`, the name, and `.tmp`.
const NAME_MAX: usize = FILE.len() + FILE_NAME_MAX + TEMP.len();
type Name = String<NAME_MAX>;
type Path = String<{ DIR.len() + 1 + NAME_MAX }>;

/// Files one pass of [`ExtStore::sweep`] removes.
const SWEEP: usize = 4;

/// What reading the guard record found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GuardRead<const N: usize> {
    /// There is no record, on a volume that can be read.
    NeverWritten,
    /// The record.
    Bytes([u8; N]),
    /// There is, or may be, a record that cannot be read. Its content is lost: do not go on as
    /// if there were none.
    Unreadable,
}

/// Why [`ExtStore::commit`] or [`ExtStore::commit_from`] failed, and what the volume holds now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommitError {
    /// Every section of the group is stored as before the call. Read the sections back, go on
    /// from them, and drop what the failed change wanted done.
    Unchanged(StoreError),
    /// The device failed at the switch and cannot say which side it is on: the group is stored
    /// as before the call or with the whole change, never a mix. Take no more input, do nothing
    /// of what the change wanted done, and restart. The boot reads the sections and finds one of
    /// the two.
    Unknown(StoreError),
    /// The index of the group is damaged, missing, or of a format this firmware does not know.
    /// Nothing was written. Its sections cannot be read either: do not run on the state in
    /// memory.
    ///
    /// Ask [`ExtStore::is_newer`] which it is. The state of a newer firmware is not lost:
    /// that firmware reads it again once it is reinstalled. For this one only
    /// [`ExtStore::delete_group`] ends it, which is the owner's choice alone.
    IndexLost,
}

impl fmt::Display for CommitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unchanged(e) => write!(f, "not stored, the old state is in place: {e}"),
            Self::Unknown(e) => write!(f, "the old or the new state is stored: {e}"),
            Self::IndexLost => f.write_str("the index of the group cannot be read"),
        }
    }
}

impl core::error::Error for CommitError {}

/// One part of an extension's state, for [`ExtStore::commit`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Section<'a> {
    /// Which section, below [`SECTIONS_MAX`].
    pub id: u8,
    /// Its whole new content.
    pub data: &'a [u8],
}

/// Gives the content of sections in parts, for [`ExtStore::commit_from`]: state that is encoded
/// while it is written never needs a buffer as long as a section.
pub trait SectionSource {
    /// Length of section `id` in bytes, or `None` if there is nothing to store for it (the source
    /// does not know the section, or its state is not usable). `Some(0)` stores an empty section;
    /// `None` fails the whole commit. A commit asks once for each section, before it writes
    /// anything.
    fn len(&self, id: u8) -> Option<usize>;

    /// Puts the bytes of section `id` from offset `at` on into the front of `out` and returns how
    /// many. Each may be fewer than fit, but at least 1: a commit never asks for bytes past
    /// [`Self::len`], so 0 says that the content ended early, and fails the commit.
    ///
    /// The parts of a section are asked for once each and in order. They should all be of one
    /// state: do not change it before the commit has returned.
    fn read(&mut self, id: u8, at: usize, out: &mut [u8]) -> usize;
}

/// The sections of an [`ExtStore::commit`], as a source.
struct Slices<'a>(&'a [Section<'a>]);

impl Slices<'_> {
    fn data(&self, id: u8) -> Option<&[u8]> {
        self.0.iter().find(|s| s.id == id).map(|s| s.data)
    }
}

impl SectionSource for Slices<'_> {
    fn len(&self, id: u8) -> Option<usize> {
        self.data(id).map(<[u8]>::len)
    }

    fn read(&mut self, id: u8, at: usize, out: &mut [u8]) -> usize {
        let rest = self.data(id).and_then(|d| d.get(at..)).unwrap_or_default();
        SliceSource::new(rest).next_chunk(out)
    }
}

/// Section `id` of `src` on its way to its slot. The length and the CRC-32 are those of the bytes
/// handed to the storage, so they fit the slot whatever the source does.
struct Outflow<'a> {
    /// Not generic: `commit` and `commit_from` share one copy of the storage code in flash.
    src: &'a mut dyn SectionSource,
    id: u8,
    /// What the source said at the start of the commit.
    len: usize,
    /// Bytes handed out.
    at: usize,
    crc: Crc32,
    /// The source gave nothing, or claims more than it was asked for: it is not asked again.
    broken: bool,
}

impl WriteSource for Outflow<'_> {
    fn next_chunk(&mut self, buf: &mut [u8]) -> usize {
        let want = buf.len().min(self.len - self.at);
        if want == 0 || self.broken {
            return 0;
        }
        let out = &mut buf[..want];
        let n = self.src.read(self.id, self.at, out);
        match out.get(..n) {
            Some(part) if n > 0 => {
                self.crc.add(part);
                self.at += n;
                n
            }
            _ => {
                self.broken = true;
                0
            }
        }
    }
}

impl Outflow<'_> {
    /// The CRC-32, if the whole section was handed out.
    fn finish(&self) -> Result<u32, StoreError> {
        if self.at == self.len {
            Ok(self.crc.value())
        } else {
            Err(StoreError::Io)
        }
    }
}

/// A buffer that is wiped when it goes out of use, also when the future that holds it is dropped.
struct Wiped<'a>(&'a mut [u8]);

impl Drop for Wiped<'_> {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

/// One of the two files of a section.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Slot {
    A,
    B,
}

impl Slot {
    const BOTH: [Self; 2] = [Self::A, Self::B];

    const fn other(self) -> Self {
        match self {
            Self::A => Self::B,
            Self::B => Self::A,
        }
    }
}

/// Where the current content of a section is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Entry {
    slot: Slot,
    len: u32,
    crc: u32,
}

const MAGIC: [u8; 3] = *b"XIX";
/// Format of the index and of the slots it names. Another number is refused, never overwritten. A
/// later format must keep the magic and count this up, so that [`ExtStore::is_newer`] knows it.
const VERSION: u8 = 1;
/// Magic and version.
const HEAD: [u8; 4] = [MAGIC[0], MAGIC[1], MAGIC[2], VERSION];
/// Slot (0 none, 1 A, 2 B), length and CRC-32, both little endian.
const ENTRY_LEN: usize = 9;
const ENTRIES_LEN: usize = ENTRY_LEN * SECTIONS_MAX as usize;
/// Magic, version, entries, CRC-32 of all before it.
const INDEX_LEN: usize = HEAD.len() + ENTRIES_LEN + 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Index([Option<Entry>; SECTIONS_MAX as usize]);

impl Index {
    const EMPTY: Self = Self([None; SECTIONS_MAX as usize]);

    fn get(&self, id: u8) -> Option<Entry> {
        self.0.get(usize::from(id)).copied().flatten()
    }

    fn encode(&self) -> [u8; INDEX_LEN] {
        let mut out = [0u8; INDEX_LEN];
        let (body, crc) = out.split_at_mut(INDEX_LEN - 4);
        let (head, entries) = body.split_at_mut(HEAD.len());
        head.copy_from_slice(&HEAD);
        for (raw, entry) in entries
            .as_chunks_mut::<ENTRY_LEN>()
            .0
            .iter_mut()
            .zip(&self.0)
        {
            if let Some(e) = entry {
                raw[0] = match e.slot {
                    Slot::A => 1,
                    Slot::B => 2,
                };
                raw[1..5].copy_from_slice(&e.len.to_le_bytes());
                raw[5..9].copy_from_slice(&e.crc.to_le_bytes());
            }
        }
        crc.copy_from_slice(&crc32(body).to_le_bytes());
        out
    }

    /// `None` for anything [`Self::encode`] does not write.
    fn decode(raw: &[u8; INDEX_LEN]) -> Option<Self> {
        let (body, crc) = raw.split_last_chunk::<4>()?;
        let entries = body.strip_prefix(&HEAD)?;
        if crc32(body) != u32::from_le_bytes(*crc) {
            return None;
        }
        let mut out = Self::EMPTY;
        for (entry, raw) in out.0.iter_mut().zip(entries.as_chunks::<ENTRY_LEN>().0) {
            let [slot, l0, l1, l2, l3, c0, c1, c2, c3] = *raw;
            let slot = match slot {
                0 if *raw == [0; ENTRY_LEN] => continue,
                1 => Slot::A,
                2 => Slot::B,
                _ => return None,
            };
            *entry = Some(Entry {
                slot,
                len: u32::from_le_bytes([l0, l1, l2, l3]),
                crc: u32::from_le_bytes([c0, c1, c2, c3]),
            });
        }
        Some(out)
    }
}

/// CRC-32 (IEEE 802.3, reflected, polynomial 0xEDB88320), bit by bit: no table in flash.
#[derive(Clone, Copy)]
struct Crc32(u32);

impl Crc32 {
    const fn new() -> Self {
        Self(!0)
    }

    fn add(&mut self, data: &[u8]) {
        for &b in data {
            self.0 ^= u32::from(b);
            for _ in 0..8 {
                self.0 = (self.0 >> 1) ^ (0xEDB8_8320 & (self.0 & 1).wrapping_neg());
            }
        }
    }

    const fn value(self) -> u32 {
        !self.0
    }
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = Crc32::new();
    crc.add(data);
    crc.value()
}

/// Joins the parts of a path. They always fit: the callers checked the variable one.
fn path(parts: &[&str]) -> Result<Path, StoreError> {
    let mut p = Path::new();
    for s in parts {
        p.push_str(s).map_err(|_| StoreError::Io)?;
    }
    Ok(p)
}

/// Appends `n` as two digits.
fn push_two(p: &mut Path, n: u8) -> Result<(), StoreError> {
    for d in [n / 10 % 10, n % 10] {
        p.push(char::from(b'0' + d)).map_err(|_| StoreError::Io)?;
    }
    Ok(())
}

/// The path of the index of `group`; refuses a group that does not exist.
fn index_path(group: u8) -> Result<Path, StoreError> {
    if group >= GROUPS_MAX {
        return Err(StoreError::Io);
    }
    let mut p = path(&["/x/i"])?;
    push_two(&mut p, group)?;
    Ok(p)
}

fn slot_path(group: u8, id: u8, slot: Slot, suffix: &str) -> Result<Path, StoreError> {
    let mut p = path(&["/x/s"])?;
    push_two(&mut p, group)?;
    push_two(&mut p, id)?;
    p.push_str(match slot {
        Slot::A => "a",
        Slot::B => "b",
    })
    .and_then(|()| p.push_str(suffix))
    .map_err(|_| StoreError::Io)?;
    Ok(p)
}

/// The group, section and slot of a file name [`slot_path`] makes (without the directory).
fn parse_slot(name: &str) -> Option<(u8, u8, Slot)> {
    let &[b's', g1, g0, i1, i0, ab] = name.as_bytes() else {
        return None;
    };
    let two = |hi: u8, lo: u8| {
        (hi.is_ascii_digit() && lo.is_ascii_digit()).then(|| (hi - b'0') * 10 + (lo - b'0'))
    };
    let slot = match ab {
        b'a' => Slot::A,
        b'b' => Slot::B,
        _ => return None,
    };
    let (group, id) = (two(g1, g0)?, two(i1, i0)?);
    (group < GROUPS_MAX && id < SECTIONS_MAX).then_some((group, id, slot))
}

/// Whether `name` has only characters the store uses in the names of its files.
fn own_alphabet(name: &str) -> bool {
    name.bytes()
        .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'_' | b'.' | b'-'))
}

/// Whether a plain file can have this name. Not one that ends in `.tmp`: the store writes the
/// new content of `a` to `a.tmp` first, which would destroy a file of that name.
fn valid_name(name: &str) -> bool {
    (1..=FILE_NAME_MAX).contains(&name.len()) && own_alphabet(name) && !name.ends_with(TEMP)
}

fn file_path(name: &str, suffix: &str) -> Result<Path, StoreError> {
    if !valid_name(name) {
        return Err(StoreError::Io);
    }
    path(&[DIR, "/", FILE, name, suffix])
}

/// Most blocks a file of `len` bytes takes. Every block but the first starts with pointers to
/// earlier ones, less than 8 bytes a block on average.
fn blocks_for(len: usize, block_size: u32) -> u32 {
    let usable = block_size.saturating_sub(8).max(1);
    u32::try_from(len).map_or(u32::MAX, |n| n.div_ceil(usable))
}

/// Treats a file that is not there as removed.
fn gone(r: Result<(), StoreError>) -> Result<(), StoreError> {
    match r {
        Err(StoreError::NotFound) => Ok(()),
        r => r,
    }
}

/// How full the volume of the extension is ([`ExtStore::space`]), in blocks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Space {
    /// Bytes per block.
    pub block_size: u32,
    /// All blocks of the volume.
    pub total: u32,
    /// Blocks not in use.
    pub free: u32,
    /// Blocks a commit must leave free: [`RESERVE_BLOCKS`].
    pub reserve: u32,
}

impl Space {
    /// Blocks that the sections of one commit may take now, also if it is the first one of its
    /// group. A commit writes the new sections next to the old ones, so to be able to replace a
    /// state later, leave as much free as it takes.
    pub const fn for_sections(&self) -> u32 {
        self.free
            .saturating_sub(self.reserve + METADATA_BLOCKS + FIRST_INDEX_COPIES as u32)
    }

    /// Most blocks a section or a plain file of `len` bytes takes. An empty one takes none.
    pub fn blocks_for(&self, len: usize) -> u32 {
        blocks_for(len, self.block_size)
    }
}

/// An extension's view of the node's storage.
///
/// Errors mean the same everywhere: [`StoreError::NotFound`] was never written,
/// [`StoreError::Corrupt`] was written and is lost, [`StoreError::NoSpace`] would not fit or not
/// leave the reserve, [`StoreError::Io`] is a device error, a volume that is not in use
/// ([`Storage::discards_writes`]) or an argument that is not valid.
pub struct ExtStore<'a, S: Storage> {
    st: &'a mut S,
    /// A bit per group in which no index and no slot was found, and none was written since:
    /// spares the search for slots.
    blank: u32,
}

const _: () = assert!(GROUPS_MAX as u32 <= u32::BITS);

impl<S: Storage> fmt::Debug for ExtStore<'_, S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExtStore").finish_non_exhaustive()
    }
}

impl<'a, S: Storage> ExtStore<'a, S> {
    /// The extension's files on `st`. Reads and writes nothing yet.
    pub fn new(st: &'a mut S) -> Self {
        Self { st, blank: 0 }
    }

    /// How much space there is, or `None` if the storage has no limit worth checking (a host
    /// test). The owner's files are on the same volume, so it can shrink at any time. A commit or a
    /// write that does not fit is refused in any case: this is for asking before starting on
    /// something that needs more than one.
    ///
    /// # Errors
    ///
    /// As [`ExtStore`].
    pub async fn space(&mut self) -> Result<Option<Space>, StoreError> {
        self.in_use()?;
        let total = self.st.total_blocks(DIR);
        Ok(match (self.st.free_blocks(DIR).await?, total) {
            (Some(FreeBlocks { free, block_size }), Some(total)) => Some(Space {
                block_size,
                total,
                free,
                reserve: RESERVE_BLOCKS,
            }),
            _ => None,
        })
    }

    /// Reads the guard record, with up to 3 tries. Never writes.
    ///
    /// A record of another length than `N` is [`GuardRead::Unreadable`]: a firmware that changes
    /// the length must convert the old record. `N` is at most [`GUARD_MAX`], checked when the
    /// caller is compiled.
    pub async fn read_guard<const N: usize>(&mut self) -> GuardRead<N> {
        const { assert!(N <= GUARD_MAX) };
        let mut b = [0u8; N];
        match self.read_whole(GUARD, &mut b, |_| true).await {
            Ok(()) => GuardRead::Bytes(b),
            Err(StoreError::NotFound) => GuardRead::NeverWritten,
            Err(_) => GuardRead::Unreadable,
        }
    }

    /// Replaces the guard record: after a power cut it holds the old bytes or the new ones.
    ///
    /// Only the first record needs free blocks and leaves the reserve. Replacing one takes no
    /// block, so on littlefs it works on a volume that is full to the last block (tested over
    /// more writes than littlefs makes before it moves a directory). Not when the flash fails:
    /// a block that wears out can only be replaced while another one is free.
    ///
    /// # Errors
    ///
    /// As [`ExtStore`]; [`StoreError::Io`] for more than [`GUARD_MAX`] bytes. The record may hold
    /// the old or the new bytes: read it again.
    pub async fn write_guard(&mut self, b: &[u8]) -> Result<(), StoreError> {
        if b.len() > GUARD_MAX {
            return Err(StoreError::Io);
        }
        self.in_use()?;
        if self.st.len(GUARD).await == Err(StoreError::NotFound) {
            self.make_room(RESERVE_BLOCKS, [b.len()].into_iter())
                .await?;
        }
        self.put(GUARD, b).await
    }

    /// Deletes the guard record, which then counts as never written. Only on the owner's order.
    ///
    /// # Errors
    ///
    /// As [`ExtStore`]; a record that is not there is no error.
    pub async fn delete_guard(&mut self) -> Result<(), StoreError> {
        self.in_use()?;
        gone(self.st.remove(GUARD).await)
    }

    /// Whether the owner switched the extension off. Up to 3 tries; never writes.
    ///
    /// # Errors
    ///
    /// As [`ExtStore`], if the volume does not say.
    pub(crate) async fn read_off(&mut self) -> Result<bool, StoreError> {
        self.in_use()?;
        let mut last = StoreError::Io;
        for _ in 0..READ_TRIES {
            match self.st.len(OFF).await {
                Ok(_) => return Ok(true),
                Err(StoreError::NotFound) => return Ok(false),
                Err(e) => last = e,
            }
        }
        Err(last)
    }

    /// Stores the owner's switch.
    ///
    /// The one write that may use the reserve: the owner must be able to switch off an extension
    /// that filled the volume. The file is so short that it takes no block, except for `/x`
    /// itself if that does not exist yet, and it stays while the extension writes nothing.
    ///
    /// # Errors
    ///
    /// As [`ExtStore`].
    pub(crate) async fn write_off(&mut self, off: bool) -> Result<(), StoreError> {
        self.in_use()?;
        if !off {
            return gone(self.st.remove(OFF).await);
        }
        match self.put(OFF, b"1").await {
            Err(StoreError::NoSpace) => {
                let _ = self.clean_up().await;
                self.put(OFF, b"1").await
            }
            r => r,
        }
    }

    /// Replaces the content of the sections of `group` in `dirty`, all or none; the others and
    /// the other groups stay. [`Self::commit_from`] does the same for content that is not in one
    /// piece in RAM.
    ///
    /// The future is about 1.4 KiB on a Cortex-M4 with the in-memory store (a test bounds it on
    /// the host): a few copies of the index, on top of what the storage backend needs. No
    /// section data is copied, it is written from the caller's slices.
    ///
    /// After `Ok` the change is stored: the caller carries out everything that was to follow it,
    /// even if one of these steps fails, because nothing gives them again. After an error it
    /// carries out none of them; each [`CommitError`] says what to do instead.
    ///
    /// A future of this or of [`Self::commit_from`] that is dropped before it is done (a timeout,
    /// a `select`) counts as [`CommitError::Unknown`]: the group is stored as before or with the
    /// whole change, and nobody says which. Do as after that error.
    ///
    /// # Errors
    ///
    /// [`CommitError`]. A group or an id that is too high, or an id given twice, is
    /// [`CommitError::Unchanged`] with [`StoreError::Io`].
    pub async fn commit(&mut self, group: u8, dirty: &[Section<'_>]) -> Result<(), CommitError> {
        let mut ids = Vec::<u8, { SECTIONS_MAX as usize }>::new();
        for s in dirty {
            // More than there are: one is too high or given twice.
            ids.push(s.id)
                .map_err(|_| CommitError::Unchanged(StoreError::Io))?;
        }
        self.commit_from(group, &ids, &mut Slices(dirty)).await
    }

    /// [`Self::commit`] with the content of the sections `ids` taken from `src` in small parts,
    /// while they are written. The same bytes end up on the volume, with the same errors and the
    /// same reserve.
    ///
    /// The parts go through the buffer of the storage backend (128 bytes on the stack with
    /// littlefs); the future is no larger than that of `commit`.
    ///
    /// The index gets the length and the CRC-32 of the bytes that were written, so it always fits
    /// its slots, also if `src` gives other bytes when asked again. It cannot tell whether those
    /// bytes make sense together: that is up to `src`.
    ///
    /// # Errors
    ///
    /// As [`Self::commit`]. A source that has nothing for one of `ids` ([`SectionSource::len`] is
    /// `None`) is [`CommitError::Unchanged`] with [`StoreError::Io`] before anything is written.
    /// So is, before the switch, one that ends before its length, or says it gave more than it
    /// was asked for: nothing is filled up or cut off.
    pub async fn commit_from(
        &mut self,
        group: u8,
        ids: &[u8],
        src: &mut dyn SectionSource,
    ) -> Result<(), CommitError> {
        let index = index_path(group).map_err(CommitError::Unchanged)?;
        self.in_use().map_err(CommitError::Unchanged)?;
        for (i, id) in ids.iter().enumerate() {
            if *id >= SECTIONS_MAX || ids.iter().take(i).any(|other| other == id) {
                return Err(CommitError::Unchanged(StoreError::Io));
            }
        }
        if ids.is_empty() {
            return Ok(());
        }
        let (old, first) = match self.load_index(group).await {
            Ok(ix) => (ix, false),
            Err(StoreError::NotFound) => (Index::EMPTY, true),
            Err(StoreError::Corrupt) => return Err(CommitError::IndexLost),
            Err(e) => return Err(CommitError::Unchanged(e)),
        };
        // The lengths are asked for once, so what is checked for room is what is written. The
        // CRCs follow with the writes.
        let mut new = old;
        for &id in ids {
            let slot = old.get(id).map_or(Slot::A, |e| e.slot.other());
            let Some(len) = src.len(id) else {
                return Err(CommitError::Unchanged(StoreError::Io));
            };
            let len =
                u32::try_from(len).map_err(|_| CommitError::Unchanged(StoreError::NoSpace))?;
            if let Some(entry) = new.0.get_mut(usize::from(id)) {
                *entry = Some(Entry { slot, len, crc: 0 });
            }
        }
        // The index is written next to the old one; the first commit writes it twice.
        let index_copies = if first { FIRST_INDEX_COPIES } else { 1 };
        let lens = ids
            .iter()
            .filter_map(|&id| new.get(id))
            .map(|e| usize::try_from(e.len).unwrap_or(usize::MAX));
        self.make_room(
            RESERVE_BLOCKS,
            lens.chain(core::iter::repeat_n(INDEX_LEN, index_copies)),
        )
        .await
        .map_err(CommitError::Unchanged)?;
        if first {
            self.put(&index, &Index::EMPTY.encode())
                .await
                .map_err(CommitError::Unchanged)?;
        }
        self.blank &= !(1 << group);

        for &id in ids {
            // Each has an entry since the loop above.
            let Some(entry) = new.0.get_mut(usize::from(id)).and_then(Option::as_mut) else {
                continue;
            };
            match self.put_section(group, id, *entry, src).await {
                Ok(crc) => entry.crc = crc,
                Err(e) => {
                    self.drop_slots(group, ids, &old).await;
                    return Err(CommitError::Unchanged(e));
                }
            }
        }
        if let Err(e) = self.put(&index, &new.encode()).await {
            // A device can fail after the switch. What the volume holds decides.
            match self.load_index(group).await {
                Ok(now) if now == new => {}
                Ok(now) if now == old => {
                    self.drop_slots(group, ids, &old).await;
                    return Err(CommitError::Unchanged(e));
                }
                // Keep both copies.
                _ => return Err(CommitError::Unknown(e)),
            }
        }
        self.drop_slots(group, ids, &new).await;
        Ok(())
    }

    /// Writes section `id` from `src` to the slot of `entry`; returns the CRC-32 of what it wrote.
    async fn put_section(
        &mut self,
        group: u8,
        id: u8,
        entry: Entry,
        src: &mut dyn SectionSource,
    ) -> Result<u32, StoreError> {
        let p = slot_path(group, id, entry.slot, "")?;
        let mut flow = Outflow {
            src,
            id,
            len: usize::try_from(entry.len).map_err(|_| StoreError::NoSpace)?,
            at: 0,
            crc: Crc32::new(),
            broken: false,
        };
        self.st.write_atomic(&p, &mut flow).await?;
        flow.finish()
    }

    /// Reads section `id` of `group` into the front of `buf` and returns its length. After an
    /// error `buf` holds nothing of it.
    ///
    /// # Errors
    ///
    /// As [`ExtStore`]; [`StoreError::NoSpace`] if `buf` is too small. After
    /// [`StoreError::Corrupt`] the section is lost, or with the index the whole group, unless a
    /// newer firmware wrote it ([`Self::is_newer`]): do not go on as if it had been empty.
    pub async fn read_section(
        &mut self,
        group: u8,
        id: u8,
        buf: &mut [u8],
    ) -> Result<usize, StoreError> {
        let (p, e) = self.locate(group, id).await?;
        let len = usize::try_from(e.len).map_err(|_| StoreError::NoSpace)?;
        let buf = buf.get_mut(..len).ok_or(StoreError::NoSpace)?;
        match self.read_whole(&p, buf, |b| crc32(b) == e.crc).await {
            Ok(()) => Ok(len),
            Err(err) => {
                buf.fill(0);
                Err(match err {
                    // The index names it, so it was there.
                    StoreError::NotFound => StoreError::Corrupt,
                    err => err,
                })
            }
        }
    }

    /// Reads section `id` of `group` in parts, for one that is longer than the RAM there is for it:
    /// hands each part to `sink` with its offset, in order and without gaps, and returns the
    /// length. An empty section has no parts.
    ///
    /// **Act on the parts only after `Ok`** (of every section, if a state has several). The section is read twice. The first time only its
    /// length and CRC-32 are checked, so `sink` never sees a damaged section. The second time
    /// `sink` gets the parts, and the same check runs along, because a read can go wrong that went
    /// well a moment ago. The result comes last. Within one call `sink` never gets a part again.
    ///
    /// `sink` cannot stop the reading, so it keeps its own first error and ignores the parts after
    /// it. If either side failed, drop or reset everything read so far, that of the sections before
    /// too, and start again from the first section or give up:
    ///
    /// ```ignore
    /// let mut bad = None;
    /// let read = st.read_section_parts(GROUP, id, &mut buf, |at, part| {
    ///     if bad.is_none() {
    ///         bad = state.decode(id, at, part).err();
    ///     }
    /// });
    /// if read.await.is_err() || bad.is_some() {
    ///     state.reset(); // and no section after this one
    /// }
    /// ```
    ///
    /// The future is about 0.5 KiB on a Cortex-M4, without `buf`.
    ///
    /// `buf` takes one part at a time. Once the call has returned, or its future was dropped, `buf`
    /// holds nothing of the section. Each part opens the file twice,
    /// so a few hundred bytes are much faster than a few.
    ///
    /// # Errors
    ///
    /// As [`Self::read_section`]; [`StoreError::NoSpace`] only if `buf` is empty and the section
    /// is not. [`StoreError::Io`] also if the second reading differs from the first; calling again
    /// at once is fine after it.
    pub async fn read_section_parts(
        &mut self,
        group: u8,
        id: u8,
        buf: &mut [u8],
        mut sink: impl FnMut(usize, &[u8]),
    ) -> Result<usize, StoreError> {
        let (p, e) = self.locate(group, id).await?;
        let len = usize::try_from(e.len).map_err(|_| StoreError::NoSpace)?;
        if buf.is_empty() && len > 0 {
            return Err(StoreError::NoSpace);
        }
        let buf = Wiped(buf);
        let mut r = Err(StoreError::Io);
        for _ in 0..READ_TRIES {
            r = self.stream(&p, &e, buf.0, &mut |_, _| {}).await;
            if r.is_ok() {
                break;
            }
        }
        if r.is_ok() {
            r = match self.stream(&p, &e, buf.0, &mut sink).await {
                // It was whole a moment ago: the reading failed, the section is not lost.
                Err(StoreError::Corrupt) => Err(StoreError::Io),
                r => r,
            };
        }
        r.map(|()| len)
    }

    /// Reads the slot of `e` once, in parts of up to `buf.len()` bytes, and checks its length and
    /// CRC-32 at the end.
    async fn stream(
        &mut self,
        path: &str,
        e: &Entry,
        buf: &mut [u8],
        sink: &mut dyn FnMut(usize, &[u8]),
    ) -> Result<(), StoreError> {
        // The index names the file, so it was there.
        let lost = |e| match e {
            StoreError::NotFound => StoreError::Corrupt,
            e => e,
        };
        if self.st.len(path).await.map_err(lost)? != e.len {
            return Err(StoreError::Corrupt);
        }
        let len = usize::try_from(e.len).map_err(|_| StoreError::NoSpace)?;
        let (mut at, mut crc) = (0, Crc32::new());
        while at < len {
            let want = buf.len().min(len - at);
            let offset = u32::try_from(at).map_err(|_| StoreError::Corrupt)?;
            let n = self.st.read(path, offset, &mut buf[..want]).await;
            let part = match n.map_err(lost)? {
                0 => return Err(StoreError::Corrupt),
                n => buf.get(..n).ok_or(StoreError::Io)?,
            };
            crc.add(part);
            sink(at, part);
            at += part.len();
        }
        if crc.value() == e.crc {
            Ok(())
        } else {
            Err(StoreError::Corrupt)
        }
    }

    /// Where the current content of section `id` of `group` is.
    async fn locate(&mut self, group: u8, id: u8) -> Result<(Path, Entry), StoreError> {
        if id >= SECTIONS_MAX {
            return Err(StoreError::Io);
        }
        let ix = self.load_index(group).await?;
        let e = ix.get(id).ok_or(StoreError::NotFound)?;
        Ok((slot_path(group, id, e.slot, "")?, e))
    }

    /// Whether a newer firmware wrote the index of `group`, in a format this one does not know:
    /// tells such a group from a lost one after [`StoreError::Corrupt`] or
    /// [`CommitError::IndexLost`]. Its state is whole, and the newer firmware reads it again once
    /// it is reinstalled. Tell the owner, who alone may choose [`Self::delete_group`] instead.
    ///
    /// Goes by the first bytes of the index only, so damage to just the version byte can look
    /// like this too.
    ///
    /// # Errors
    ///
    /// As [`ExtStore`]; an index that is not there is not newer.
    pub async fn is_newer(&mut self, group: u8) -> Result<bool, StoreError> {
        let index = index_path(group)?;
        self.in_use()?;
        let mut head = [0u8; HEAD.len()];
        match self.st.read(&index, 0, &mut head).await {
            Ok(n) => Ok(n == head.len() && head.starts_with(&MAGIC) && head[3] > VERSION),
            Err(StoreError::NotFound) => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Deletes every section of `group`, which then counts as never written: for state that is no
    /// longer wanted, and the way out of a lost index. Only on the owner's order.
    ///
    /// One atomic write empties the index first, so after a power cut or an error the group is
    /// as it was or empty. The one exception is a volume with no block free for that write: the
    /// index is removed first then, and after a cut or an error the group is as it was, lost as a
    /// whole ([`StoreError::Corrupt`], [`CommitError::IndexLost`]) or gone. In every case
    /// calling it again finishes the deletion.
    ///
    /// # Errors
    ///
    /// As [`ExtStore`]; a group that is not there is no error.
    pub async fn delete_group(&mut self, group: u8) -> Result<(), StoreError> {
        let index = index_path(group)?;
        self.in_use()?;
        if self.load_index(group).await == Err(StoreError::NotFound) {
            return Ok(());
        }
        match self.put(&index, &Index::EMPTY.encode()).await {
            Ok(()) => {}
            // No room for the empty index. The old one must not outlive any slot it names, or the
            // sections that are left would still read as good.
            Err(StoreError::NoSpace) => gone(self.st.remove(&index).await)?,
            Err(e) => return Err(e),
        }
        let mut r = Ok(());
        for id in 0..SECTIONS_MAX {
            for slot in Slot::BOTH {
                r = r.and(gone(self.st.remove(&slot_path(group, id, slot, "")?).await));
            }
        }
        // The empty index goes last: without it, slots that are left look like a lost index.
        r?;
        gone(self.st.remove(&index).await)
    }

    /// Removes what interrupted writes left behind: slots no index names, and every temporary
    /// file. Call it once at boot. Without it at most one unused slot per section stays, until
    /// the next commit of that section.
    ///
    /// # Errors
    ///
    /// As [`ExtStore`], the first one; the other groups are cleaned all the same. No slot of a
    /// group without a readable index is removed, for it could be the last copy. A backend
    /// without [`Storage::list_files`] gives [`StoreError::Io`].
    pub async fn clean_up(&mut self) -> Result<(), StoreError> {
        self.in_use()?;
        let mut groups = 0u32;
        self.sweep(|name| {
            if let Some((group, ..)) = parse_slot(name) {
                groups |= 1 << group;
            }
            name.ends_with(TEMP)
        })
        .await?;
        let mut r = Ok(());
        for group in (0..GROUPS_MAX).filter(|g| groups & (1 << g) != 0) {
            let cleaned = match self.load_index(group).await {
                Ok(ix) => {
                    self.sweep(|name| {
                        parse_slot(name).is_some_and(|(g, id, slot)| {
                            g == group && ix.get(id).map(|e| e.slot) != Some(slot)
                        })
                    })
                    .await
                }
                Err(e) => Err(e),
            };
            r = r.and(cleaned);
        }
        r
    }

    /// Replaces the plain file `name`: 1 to [`FILE_NAME_MAX`] characters of `a-z`, `0-9`, `_`,
    /// `.` and `-`, not ending in `.tmp`. After a power cut the file is the old or the new one.
    ///
    /// Leaves [`FILE_RESERVE_BLOCKS`] free, more than a commit does, so that plain files do not
    /// take the room the sections need. [`Self::write_file_keeping`] leaves what you ask for.
    ///
    /// # Errors
    ///
    /// As [`ExtStore`].
    pub async fn write_file(&mut self, name: &str, data: &[u8]) -> Result<(), StoreError> {
        self.write_file_keeping(name, data, FILE_RESERVE_BLOCKS - RESERVE_BLOCKS)
            .await
    }

    /// As [`Self::write_file`], but leaves [`RESERVE_BLOCKS`] and `keep` more blocks free. The
    /// [`RESERVE_BLOCKS`] are the owner's: no `keep` gives them away.
    ///
    /// For an extension that counts itself, with [`Self::space`], what its next commit needs. For
    /// a commit whose sections take `n` blocks ([`Space::blocks_for`]), `keep` is `n + 4`: two for
    /// the copies of the index and two of metadata. [`Space::for_sections`] is then at least `n`
    /// after the write. Any other extension should use [`Self::write_file`].
    ///
    /// With a `keep` of 0 the file may take all the room there is for commits. They then fail with
    /// [`StoreError::NoSpace`], and the state cannot be saved until a file is deleted.
    ///
    /// # Errors
    ///
    /// As [`ExtStore`].
    pub async fn write_file_keeping(
        &mut self,
        name: &str,
        data: &[u8],
        keep: u32,
    ) -> Result<(), StoreError> {
        let p = file_path(name, "")?;
        self.in_use()?;
        self.make_room(
            RESERVE_BLOCKS.saturating_add(keep),
            [data.len()].into_iter(),
        )
        .await?;
        self.put(&p, data).await
    }

    /// Reads up to `buf.len()` bytes of the plain file `name` from offset `at`; returns the
    /// count, 0 at the end. The content is not checked: a file that matters needs a hash.
    ///
    /// # Errors
    ///
    /// As [`ExtStore`].
    pub async fn read_file(
        &mut self,
        name: &str,
        at: u32,
        buf: &mut [u8],
    ) -> Result<usize, StoreError> {
        let p = file_path(name, "")?;
        self.in_use()?;
        self.st.read(&p, at, buf).await
    }

    /// Deletes the plain file `name`, and what an interrupted write of it left.
    ///
    /// # Errors
    ///
    /// As [`ExtStore`]; [`StoreError::NotFound`] if there is no such file.
    pub async fn remove_file(&mut self, name: &str) -> Result<(), StoreError> {
        let p = file_path(name, "")?;
        let tmp = file_path(name, ".tmp")?;
        self.in_use()?;
        let _ = self.st.remove(&tmp).await;
        self.st.remove(&p).await
    }

    /// Removes every plain file whose name `keep` refuses, and what interrupted writes of plain
    /// files left: the way to get rid of files nobody remembers after a power cut. `keep` must
    /// know the files of the whole extension, also those of a part whose state could not be
    /// loaded. It can be asked about a name more than once and must answer the same.
    ///
    /// # Errors
    ///
    /// As [`ExtStore`]; some of the files can be gone then. A backend without
    /// [`Storage::list_files`] gives [`StoreError::Io`].
    pub async fn remove_files(
        &mut self,
        mut keep: impl FnMut(&str) -> bool,
    ) -> Result<(), StoreError> {
        self.in_use()?;
        self.sweep(|name| {
            name.strip_prefix(FILE)
                .is_some_and(|n| n.ends_with(TEMP) || (valid_name(n) && !keep(n)))
        })
        .await
    }

    /// Removes every file in `/x` that `doomed` picks by its name. A listing cannot remove files
    /// itself, so each pass notes a few names and removes them after it. The last pass shows
    /// `doomed` every name the store could have made. The others stay, whoever wrote them: too
    /// long, or with a character the store does not use, like a `/` that leads out of `/x`.
    async fn sweep(&mut self, mut doomed: impl FnMut(&str) -> bool) -> Result<(), StoreError> {
        let mut before = Name::new();
        loop {
            let mut found = Vec::<Name, SWEEP>::new();
            self.st
                .list_files(DIR, &mut |name| {
                    if !found.is_full()
                        && own_alphabet(name)
                        && doomed(name)
                        && let Ok(name) = Name::try_from(name)
                    {
                        let _ = found.push(name);
                    }
                })
                .await?;
            let Some(first) = found.first() else {
                return Ok(());
            };
            if *first == before {
                return Err(StoreError::Io); // its removal did nothing: do not go round for ever
            }
            before.clone_from(first);
            for name in &found {
                gone(self.st.remove(&path(&[DIR, "/", name])?).await)?;
            }
        }
    }

    /// On a volume that is not in use every read reports a missing file, and every write and
    /// removal reports success, so this comes before each of them.
    fn in_use(&self) -> Result<(), StoreError> {
        if self.st.discards_writes() {
            Err(StoreError::Io)
        } else {
            Ok(())
        }
    }

    async fn put(&mut self, path: &str, data: &[u8]) -> Result<(), StoreError> {
        self.st
            .write_atomic(path, &mut SliceSource::new(data))
            .await
    }

    /// Fills `buf` with the whole file, which must have that length and pass `check`; up to
    /// [`READ_TRIES`] tries. [`StoreError::NotFound`] only if the first try says so.
    async fn read_whole(
        &mut self,
        path: &str,
        buf: &mut [u8],
        check: impl Fn(&[u8]) -> bool,
    ) -> Result<(), StoreError> {
        self.in_use()?;
        let mut last = StoreError::NotFound;
        for _ in 0..READ_TRIES {
            match self.try_read_whole(path, buf).await {
                Ok(()) if check(buf) => return Ok(()),
                Ok(()) => last = StoreError::Corrupt,
                Err(StoreError::NotFound) if last == StoreError::NotFound => {
                    return Err(StoreError::NotFound);
                }
                // It was there a moment ago.
                Err(StoreError::NotFound) => last = StoreError::Corrupt,
                Err(e) => last = e,
            }
        }
        Err(last)
    }

    async fn try_read_whole(&mut self, path: &str, buf: &mut [u8]) -> Result<(), StoreError> {
        let len = self.st.len(path).await?;
        if usize::try_from(len) != Ok(buf.len()) {
            return Err(StoreError::Corrupt);
        }
        let mut got = 0;
        while let Some(rest) = buf.get_mut(got..).filter(|r| !r.is_empty()) {
            let at = u32::try_from(got).map_err(|_| StoreError::Corrupt)?;
            match self.st.read(path, at, rest).await {
                Ok(0) | Err(StoreError::NotFound) => return Err(StoreError::Corrupt),
                Ok(n) => got += n,
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    /// The index of `group`. [`StoreError::NotFound`] only if there is no slot either; an index
    /// that is missing next to a slot is [`StoreError::Corrupt`].
    async fn load_index(&mut self, group: u8) -> Result<Index, StoreError> {
        let index = index_path(group)?;
        let mut raw = [0u8; INDEX_LEN];
        let check =
            |b: &[u8]| <&[u8; INDEX_LEN]>::try_from(b).is_ok_and(|b| Index::decode(b).is_some());
        match self.read_whole(&index, &mut raw, check).await {
            Ok(()) => Index::decode(&raw).ok_or(StoreError::Corrupt),
            Err(StoreError::NotFound) if self.blank & (1 << group) != 0 => {
                Err(StoreError::NotFound)
            }
            Err(StoreError::NotFound) => {
                for id in 0..SECTIONS_MAX {
                    for slot in Slot::BOTH {
                        match self.st.len(&slot_path(group, id, slot, "")?).await {
                            Err(StoreError::NotFound) => {}
                            Ok(_) => return Err(StoreError::Corrupt),
                            Err(e) => return Err(e),
                        }
                    }
                }
                self.blank |= 1 << group;
                Err(StoreError::NotFound)
            }
            Err(e) => Err(e),
        }
    }

    /// Removes the slot of each section in `ids` that `keep` does not name. Best effort: what
    /// stays is overwritten by the next commit of the section or removed by [`Self::clean_up`].
    async fn drop_slots(&mut self, group: u8, ids: &[u8], keep: &Index) {
        for &id in ids {
            for slot in Slot::BOTH {
                if keep.get(id).map(|e| e.slot) != Some(slot)
                    && let Ok(p) = slot_path(group, id, slot, "")
                {
                    let _ = self.st.remove(&p).await;
                }
            }
        }
    }

    /// Refuses files of these lengths, all held at once next to what is there now, if they would
    /// leave fewer than `reserve` free blocks. Looks for leftovers to remove first.
    async fn make_room(
        &mut self,
        reserve: u32,
        lens: impl Iterator<Item = usize> + Clone,
    ) -> Result<(), StoreError> {
        if self.has_room(reserve, lens.clone()).await? {
            return Ok(());
        }
        let _ = self.clean_up().await;
        if self.has_room(reserve, lens).await? {
            Ok(())
        } else {
            Err(StoreError::NoSpace)
        }
    }

    async fn has_room(
        &mut self,
        reserve: u32,
        lens: impl Iterator<Item = usize>,
    ) -> Result<bool, StoreError> {
        let Some(f) = self.st.free_blocks(DIR).await? else {
            return Ok(true);
        };
        let need = lens
            .map(|n| blocks_for(n, f.block_size))
            .fold(METADATA_BLOCKS.saturating_add(reserve), u32::saturating_add);
        Ok(f.free >= need)
    }
}

#[cfg(test)]
mod tests;
