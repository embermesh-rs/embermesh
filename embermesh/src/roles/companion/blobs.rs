//! `adv_blobs`: the last raw signed advert of each contact, kept for `CMD_SHARE_CONTACT` and
//! `CMD_EXPORT_CONTACT` (ZephCore `ZephyrDataStore` `BlobRec`, `getBlobByKey`, `putBlobByKey`).
//!
//! The file is an array of 180-byte records (little-endian):
//!
//! | offset | size | field |
//! |---|---|---|
//! | 0 | 4 | `timestamp`: wall-clock seconds when stored (0 = empty slot) |
//! | 4 | 7 | `key`: the first 7 bytes of the contact's public key |
//! | 11 | 1 | `len` of the advert packet |
//! | 12 | 166 | `data`: the raw advert packet |
//! | 178 | 2 | padding, ignored on read and zero on write |
//!
//! The slot count is the file length divided by 180, so a file ZephCore made (20 on the
//! internal volume, 100 on `/ext`) is used as it is. A new file is created zero-filled with
//! [`BootCfg::adv_blob_slots`](crate::role::BootCfg::adv_blob_slots) slots. A put replaces the
//! slot with the same key, else the slot with the lowest timestamp (empty slots first).
//!
//! Unlike ZephCore, a put is skipped (reported as success) to cap flash wear when the slot of the
//! same key was written less than [`BLOB_MIN_REWRITE_SECS`] ago and the advert's app data (the
//! payload after public key, timestamp and signature: flags, position, name) is unchanged; the
//! stored advert stays a valid signed advert for share/export. A changed app data, a new key, an
//! empty slot (timestamp 0), a clock that went backwards or a stored packet that does not parse
//! always writes. A put whose advert timestamp is older than the stored advert's is a replay and
//! is skipped too.
//!
//! Nothing here touches storage on the mesh hooks' path: a put is queued ([`PutQueue`]) with the
//! timestamp taken at that moment and handled when the role reports
//! [`SaveMask::BLOBS`](crate::effects::SaveMask::BLOBS); a read for share/export is requested
//! through [`Effects::blob_read`](crate::effects::Effects::blob_read) and answered by
//! [`Persist::load_blob`](crate::role::Persist::load_blob).
//!
//! # Batching
//!
//! ZephCore rewrites the contact's slot on every advert. On littlefs that is a block erase per
//! advert (a write into the file rewrites every block from the changed one to the end, and the
//! 20-slot file is one block), which wears a small internal flash out within months on a busy
//! mesh. Here a handled put changes a record held in RAM ([`DirtySet`]) and the file is written
//! at most once per [`BLOB_FLUSH_MS`], all changed records in one pass
//! ([`Storage::patch_file`]), or earlier when the role is about to halt, when the RAM set is
//! full, or when it must be dropped (factory reset). The decision for each put (skip, which
//! slot) reads the file with the RAM records laid over it, so the file after a flush is what
//! writing every put at once would have left. Readers see the RAM records too. A power cut loses
//! the puts since the last write; the adverts come again. While a write keeps failing (its
//! backoff), a put that needs a slot beyond the full set is dropped with that write's error;
//! writing each put at once would have failed too.

use meshcore::consts::{
    PATH_COUNT_MASK, PATH_SIZE_SHIFT, PH_ROUTE_MASK, ROUTE_TYPE_TRANSPORT_DIRECT,
    ROUTE_TYPE_TRANSPORT_FLOOD,
};
use meshcore::packet::Packet;

use crate::effects::BlobKey;
use crate::storage::{Patch, Storage, StoreError, WriteSource};

/// Size of one `adv_blobs` slot: `timestamp` u32 @0, 7-byte key @4, `len` u8 @11, `data`
/// 166 B @12, 2 pad bytes @178.
pub const BLOB_REC_SIZE: usize = 180;
/// Most bytes of a stored advert: `MAX_ADVERT_PKT_LEN` = 2 + 32 + 32 + 4 + 64 + 32.
pub const BLOB_DATA_MAX: usize = 166;
/// Shortest advert ZephCore stores: public key, timestamp and signature (`PUB_KEY_SIZE + 4 +
/// SIGNATURE_SIZE`).
pub const BLOB_DATA_MIN: usize = 32 + 4 + 64;
/// Puts that can wait for the next save.
pub const PUT_QUEUE_DEPTH: usize = 4;
/// A slot of the same key is not rewritten within this many seconds when the app data is
/// unchanged (flash wear cap; ZephCore rewrites on every advert).
pub const BLOB_MIN_REWRITE_SECS: u32 = 3600;
/// The file, rooted at the volume.
pub const ADV_BLOBS_PATH: &str = "/adv_blobs";
/// The longest time a changed record waits in RAM before the file is written (15 minutes).
/// Every write rewrites at least one flash block whatever its size (littlefs copies on write),
/// and the internal volume of a board without external flash has no spare cycles for one block
/// erase per advert. The file is written once per interval, or sooner when
/// [`BLOB_DIRTY_SLOTS`] distinct slots have changed, whichever comes first; a power cut loses at
/// most this much newly heard adverts.
pub const BLOB_FLUSH_MS: u32 = 15 * 60 * 1000;
/// Changed records RAM holds before the file is written early: 16 x 180 B. A full 100-slot
/// mirror (18 KB) would not leave the nRF52840/nRF54L15 companion images their free-RAM floor.
pub const BLOB_DIRTY_SLOTS: usize = 16;

/// Slots read per storage call when scanning the file (a call mounts littlefs once).
const SCAN_SLOTS: usize = 10;
const KEY_OFF: usize = 4;
const LEN_OFF: usize = 11;
const DATA_OFF: usize = 12;
/// Bytes of a record that decide where a put goes: timestamp, key and length.
const HEAD: usize = DATA_OFF;

/// One record of the file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlobRec {
    /// When it was stored, seconds; 0 for an empty slot.
    pub timestamp: u32,
    /// The first 7 bytes of the contact's public key.
    pub key: [u8; 7],
    /// Bytes of `data` in use.
    pub len: u8,
    /// The raw advert packet.
    pub data: [u8; BLOB_DATA_MAX],
}

impl BlobRec {
    /// An empty slot.
    #[cfg(test)]
    pub const EMPTY: Self = Self {
        timestamp: 0,
        key: [0; 7],
        len: 0,
        data: [0; BLOB_DATA_MAX],
    };

    /// The record as stored, padding zero.
    pub fn to_bytes(self) -> [u8; BLOB_REC_SIZE] {
        let mut b = [0u8; BLOB_REC_SIZE];
        b[..4].copy_from_slice(&self.timestamp.to_le_bytes());
        b[KEY_OFF..KEY_OFF + 7].copy_from_slice(&self.key);
        b[LEN_OFF] = self.len;
        b[DATA_OFF..DATA_OFF + BLOB_DATA_MAX].copy_from_slice(&self.data);
        b
    }

    /// Reads a record; the padding is ignored.
    pub fn from_bytes(b: &[u8; BLOB_REC_SIZE]) -> Self {
        let mut key = [0u8; 7];
        key.copy_from_slice(&b[KEY_OFF..KEY_OFF + 7]);
        let mut data = [0u8; BLOB_DATA_MAX];
        data.copy_from_slice(&b[DATA_OFF..DATA_OFF + BLOB_DATA_MAX]);
        Self {
            timestamp: u32::from_le_bytes([b[0], b[1], b[2], b[3]]),
            key,
            len: b[LEN_OFF],
            data,
        }
    }
}

/// An advert waiting to be written.
#[derive(Clone, Copy)]
pub(crate) struct PendingPut {
    timestamp: u32,
    key: [u8; 7],
    len: u8,
    data: [u8; BLOB_DATA_MAX],
}

impl PendingPut {
    const BLANK: Self = Self {
        timestamp: 0,
        key: [0; 7],
        len: 0,
        data: [0; BLOB_DATA_MAX],
    };

    fn rec(&self) -> BlobRec {
        BlobRec {
            timestamp: self.timestamp,
            key: self.key,
            len: self.len,
            data: self.data,
        }
    }
}

/// Puts waiting for [`SaveMask::BLOBS`](crate::effects::SaveMask::BLOBS), oldest first. All
/// zero when empty.
pub(crate) struct PutQueue {
    items: [PendingPut; PUT_QUEUE_DEPTH],
    len: u8,
}

impl PutQueue {
    pub(crate) const fn new() -> Self {
        Self {
            items: [PendingPut::BLANK; PUT_QUEUE_DEPTH],
            len: 0,
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Queues `src` for `key` stamped `now_secs`. A newer advert of a key already queued
    /// replaces it. False when `src` is not storable or the queue is full of other keys.
    pub(crate) fn push(&mut self, key: &[u8], src: &[u8], now_secs: u32) -> bool {
        if key.len() < 7 || !(BLOB_DATA_MIN..=BLOB_DATA_MAX).contains(&src.len()) {
            return false;
        }
        let n = usize::from(self.len);
        let slot = match self.items[..n].iter().position(|p| p.key == key[..7]) {
            Some(i) => i,
            None if n < PUT_QUEUE_DEPTH => {
                self.len += 1;
                n
            }
            None => return false,
        };
        let p = &mut self.items[slot];
        p.timestamp = now_secs;
        p.key.copy_from_slice(&key[..7]);
        p.len = src.len() as u8; // at most BLOB_DATA_MAX
        p.data = [0; BLOB_DATA_MAX];
        p.data[..src.len()].copy_from_slice(src);
        true
    }

    /// Removes and returns the oldest put.
    fn pop(&mut self) -> Option<PendingPut> {
        if self.len == 0 {
            return None;
        }
        let first = self.items[0];
        let n = usize::from(self.len);
        self.items.copy_within(1..n, 0);
        self.items[n - 1] = PendingPut::BLANK;
        self.len -= 1;
        Some(first)
    }
}

/// Records changed in RAM and not yet in the file: slot numbers and the records as stored.
/// All zero when empty.
pub(crate) struct DirtySet {
    n: u8,
    slot: [u32; BLOB_DIRTY_SLOTS],
    rec: [[u8; BLOB_REC_SIZE]; BLOB_DIRTY_SLOTS],
}

impl DirtySet {
    const fn new() -> Self {
        Self {
            n: 0,
            slot: [0; BLOB_DIRTY_SLOTS],
            rec: [[0; BLOB_REC_SIZE]; BLOB_DIRTY_SLOTS],
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.n == 0
    }

    fn len(&self) -> usize {
        usize::from(self.n)
    }

    fn index(&self, slot: usize) -> Option<usize> {
        let slot = u32::try_from(slot).ok()?;
        self.slot[..self.len()].iter().position(|&s| s == slot)
    }

    /// The record `slot` holds in RAM, if it was changed.
    fn get(&self, slot: usize) -> Option<&[u8; BLOB_REC_SIZE]> {
        self.index(slot).map(|i| &self.rec[i])
    }

    /// Stores `rec` for `slot`. False when `slot` is new and the set is full.
    fn set(&mut self, slot: usize, rec: &BlobRec) -> bool {
        let Ok(slot32) = u32::try_from(slot) else {
            return false;
        };
        let i = match self.index(slot) {
            Some(i) => i,
            None if self.len() < BLOB_DIRTY_SLOTS => {
                self.n += 1;
                self.len() - 1
            }
            None => return false,
        };
        self.slot[i] = slot32;
        self.rec[i] = rec.to_bytes();
        true
    }

    fn clear(&mut self) {
        *self = Self::new();
    }

    /// Writes every changed record to the file in one pass, in slot order.
    async fn write<S: Storage>(&self, storage: &mut S) -> Result<(), StoreError> {
        let n = self.len();
        // Slot order, by insertion (a handful of entries; a library sort costs more code).
        let mut order = [0usize; BLOB_DIRTY_SLOTS];
        for k in 0..n {
            let mut j = k;
            while j > 0 && self.slot[order[j - 1]] > self.slot[k] {
                order[j] = order[j - 1];
                j -= 1;
            }
            order[j] = k;
        }
        let mut patches = [Patch {
            offset: 0,
            data: &[],
        }; BLOB_DIRTY_SLOTS];
        for (p, &k) in patches.iter_mut().zip(&order[..n]) {
            let off = (self.slot[k] as usize)
                .checked_mul(BLOB_REC_SIZE)
                .and_then(|o| u32::try_from(o).ok())
                .ok_or(StoreError::NoSpace)?;
            *p = Patch {
                offset: off,
                data: &self.rec[k],
            };
        }
        storage.patch_file(ADV_BLOBS_PATH, &patches[..n]).await
    }
}

/// The `adv_blobs` state of the companion: puts waiting to be handled, the records changed in
/// RAM since the last write, and when the next write is due. All zero when idle.
pub(crate) struct AdvBlobs {
    puts: PutQueue,
    dirty: DirtySet,
    /// The write is due at this ms time while `armed`.
    flush_at: u32,
    armed: bool,
    /// Write the changed records at the next [`save`](Self::save).
    force: bool,
    /// The last write failed and has not succeeded since: no early writes meanwhile.
    backoff: bool,
    /// The last write failed (taken by [`take_failed`](Self::take_failed)); with `no_space`
    /// when the volume was full.
    failed: bool,
    no_space: bool,
}

impl AdvBlobs {
    pub(crate) const fn new() -> Self {
        Self {
            puts: PutQueue::new(),
            dirty: DirtySet::new(),
            flush_at: 0,
            armed: false,
            force: false,
            backoff: false,
            failed: false,
            no_space: false,
        }
    }

    /// Queues an advert for `key` stamped `now_secs` and, if no write is scheduled, schedules
    /// one [`BLOB_FLUSH_MS`] after `now_ms`. False when the advert is not storable or the queue
    /// is full of other keys.
    pub(crate) fn push(&mut self, key: &[u8], src: &[u8], now_secs: u32, now_ms: u32) -> bool {
        let ok = self.puts.push(key, src, now_secs);
        if ok && !self.armed {
            self.armed = true;
            self.flush_at = now_ms.wrapping_add(BLOB_FLUSH_MS);
        }
        ok
    }

    /// Puts wait for [`save`](Self::save).
    pub(crate) fn has_queued(&self) -> bool {
        !self.puts.is_empty()
    }

    /// Something is not in the file yet: a queued put or a changed record.
    pub(crate) fn is_pending(&self) -> bool {
        self.has_queued() || !self.dirty.is_empty()
    }

    /// The changed records, for readers.
    pub(crate) fn dirty(&self) -> &DirtySet {
        &self.dirty
    }

    /// Asks for the changed records to be written at the next [`save`](Self::save), unless the
    /// last write failed and the backoff has not run out (`halting` overrides that, for the
    /// last chance before the node stops). False when there is nothing to write or the request
    /// is held back.
    pub(crate) fn request_flush(&mut self, halting: bool) -> bool {
        if !self.is_pending() || (self.backoff && !halting) {
            return false;
        }
        self.force = true;
        true
    }

    /// Drops everything held (a factory reset: the file is about to be erased and must not be
    /// written again).
    pub(crate) fn discard(&mut self) {
        *self = Self::new();
    }

    /// When the next write is due, if one is scheduled.
    pub(crate) fn deadline(&self) -> Option<u32> {
        self.armed.then_some(self.flush_at)
    }

    /// Whether the scheduled write time has come. True also asks for the write
    /// ([`request_flush`](Self::request_flush)); false and nothing scheduled when there was
    /// nothing to write.
    pub(crate) fn take_due(&mut self, now_ms: u32) -> bool {
        if !self.armed || (now_ms.wrapping_sub(self.flush_at) as i32) < 0 {
            return false;
        }
        self.armed = false;
        self.backoff = false;
        self.request_flush(false)
    }

    /// The last write failed and the role has not scheduled the retry yet.
    pub(crate) fn failed(&self) -> bool {
        self.failed
    }

    /// The last write failed: `Some(no_space)` once, so the role can schedule the retry.
    pub(crate) fn take_failed(&mut self) -> Option<bool> {
        core::mem::take(&mut self.failed).then_some(self.no_space)
    }

    /// Schedules the next write attempt `delay_ms` after `now_ms` (a retry after a failure).
    pub(crate) fn retry_at(&mut self, now_ms: u32, delay_ms: u32) {
        self.armed = true;
        self.flush_at = now_ms.wrapping_add(delay_ms);
        self.backoff = true;
    }

    /// Handles every queued put (reads the file, changes RAM only, except that a full set is
    /// written first), then writes the changed records if a write was requested. A put that
    /// fails is dropped (the advert comes again). A failed write keeps the records for the
    /// retry. Returns the first error after everything was tried.
    pub(crate) async fn save<S: Storage>(
        &mut self,
        storage: &mut S,
        new_file_slots: u16,
    ) -> Result<(), StoreError> {
        let mut first = None;
        while let Some(p) = self.puts.pop() {
            if let Err(e) = self.apply(storage, &p.rec(), new_file_slots).await {
                first.get_or_insert(e);
            }
        }
        if core::mem::take(&mut self.force)
            && let Err(e) = self.flush(storage).await
        {
            first.get_or_insert(e);
        }
        first.map_or(Ok(()), Err)
    }

    /// Writes the changed records. On success the set is empty; on failure it is kept.
    async fn flush<S: Storage>(&mut self, storage: &mut S) -> Result<(), StoreError> {
        if self.dirty.is_empty() {
            return Ok(());
        }
        match self.dirty.write(storage).await {
            Ok(()) => {
                self.dirty.clear();
                self.backoff = false;
                self.no_space = false;
                Ok(())
            }
            Err(e) => {
                self.backoff = true;
                self.failed = true;
                self.no_space = e == StoreError::NoSpace;
                Err(e)
            }
        }
    }

    /// `putBlobByKey` against the file with the changed records laid over it.
    async fn apply<S: Storage>(
        &mut self,
        storage: &mut S,
        rec: &BlobRec,
        new_file_slots: u16,
    ) -> Result<(), StoreError> {
        let len = ensure_file(storage, new_file_slots).await?;
        let slots = len as usize / BLOB_REC_SIZE;
        if slots == 0 {
            // A file with no whole slot: ZephCore writes slot 0 and the file grows. Written at
            // once, so the file only ever changes inside its length through a flush.
            return storage.write_at(ADV_BLOBS_PATH, 0, &rec.to_bytes()).await;
        }
        let Some(slot) = plan(storage, &self.dirty, rec, slots).await? else {
            return Ok(());
        };
        if !self.dirty.set(slot, rec) {
            // Full. Write what is held and start over; not while the last write is failing,
            // so a broken flash is not tried once per advert.
            if self.backoff {
                // The error of the failed write.
                return Err(if self.no_space {
                    StoreError::NoSpace
                } else {
                    StoreError::Io
                });
            }
            self.flush(storage).await?;
            let stored = self.dirty.set(slot, rec);
            debug_assert!(stored, "an empty set has room");
        }
        Ok(())
    }
}

/// What a pending share or export is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum BlobOp {
    /// Nothing is pending.
    None = 0,
    /// `CMD_SHARE_CONTACT`.
    Share,
    /// `CMD_EXPORT_CONTACT`.
    Export,
}

/// How long a share or export may wait for the driver's blob read before it is failed (the
/// driver drops the request when the volume was just formatted).
pub(crate) const BLOB_OP_TIMEOUT_MS: u32 = 3000;

/// The one pending share/export and the advert read for it. All zero when idle.
pub(crate) struct BlobIo {
    op: BlobOp,
    /// The contact's full public key.
    key: [u8; 32],
    asked_ms: u32,
    /// `load_blob` has run for this request.
    done: bool,
    loaded_len: u8,
    loaded_key: [u8; 7],
    loaded: [u8; BLOB_DATA_MAX],
}

impl BlobIo {
    pub(crate) const fn new() -> Self {
        Self {
            op: BlobOp::None,
            key: [0; 32],
            asked_ms: 0,
            done: false,
            loaded_len: 0,
            loaded_key: [0; 7],
            loaded: [0; BLOB_DATA_MAX],
        }
    }

    /// Starts `op` for `key`; the caller sets [`Effects::blob_read`] to the returned key.
    ///
    /// [`Effects::blob_read`]: crate::effects::Effects::blob_read
    pub(crate) fn begin(&mut self, op: BlobOp, key: &[u8; 32], now_ms: u32) -> BlobKey {
        self.op = op;
        self.key = *key;
        self.asked_ms = now_ms;
        self.done = false;
        self.loaded_len = 0;
        let mut k = [0u8; 7];
        k.copy_from_slice(&key[..7]);
        BlobKey(k)
    }

    pub(crate) fn op(&self) -> BlobOp {
        self.op
    }

    pub(crate) fn key(&self) -> &[u8; 32] {
        &self.key
    }

    /// Whether the request can be completed now: its read ran, or it waited too long.
    pub(crate) fn ready(&self, now_ms: u32) -> bool {
        self.op != BlobOp::None
            && (self.done
                || (now_ms.wrapping_sub(self.asked_ms) as i32) >= BLOB_OP_TIMEOUT_MS as i32)
    }

    /// The time the request must be looked at again, `None` when nothing is pending.
    pub(crate) fn deadline(&self, now_ms: u32) -> Option<u32> {
        match self.op {
            BlobOp::None => None,
            _ if self.done => Some(now_ms),
            _ => Some(self.asked_ms.wrapping_add(BLOB_OP_TIMEOUT_MS)),
        }
    }

    /// Takes the outcome of the driver's read for `key` (ignored if nothing waits for it).
    pub(crate) fn finish_read(&mut self, key: &BlobKey, found: Option<&BlobRec>) {
        if self.op == BlobOp::None || self.key[..7] != key.0 {
            return;
        }
        self.done = true;
        self.loaded_len = 0;
        if let Some(r) = found {
            self.loaded_key = r.key;
            self.loaded = r.data;
            self.loaded_len = r.len;
        }
    }

    /// The loaded advert of `key` copied into `dest` (`getBlobByKey`); 0 if there is none.
    pub(crate) fn serve(&self, key: &[u8], dest: &mut [u8]) -> usize {
        if self.loaded_len == 0 || key.len() < 7 || key[..7] != self.loaded_key {
            return 0;
        }
        let n = usize::from(self.loaded_len).min(dest.len());
        dest[..n].copy_from_slice(&self.loaded[..n]);
        n
    }

    /// Ends the request.
    pub(crate) fn clear(&mut self) {
        self.op = BlobOp::None;
        self.done = false;
        self.loaded_len = 0;
    }
}

/// A zero-filled file of `slots` records.
struct ZeroFile {
    left: usize,
}

impl WriteSource for ZeroFile {
    fn next_chunk(&mut self, buf: &mut [u8]) -> usize {
        let n = self.left.min(buf.len());
        buf[..n].fill(0);
        self.left -= n;
        n
    }
}

/// Creates the file with `slots` empty records if it does not exist (`checkAdvBlobFile`).
async fn ensure_file<S: Storage>(storage: &mut S, slots: u16) -> Result<u32, StoreError> {
    match storage.len(ADV_BLOBS_PATH).await {
        Ok(n) => Ok(n),
        Err(StoreError::NotFound) => {
            let total = usize::from(slots) * BLOB_REC_SIZE;
            storage
                .write_atomic(ADV_BLOBS_PATH, &mut ZeroFile { left: total })
                .await?;
            Ok(total as u32) // at most 65535 * 180, far below u32::MAX
        }
        Err(e) => Err(e),
    }
}

/// Offset of the advert payload in a raw packet: after the header, 4 transport-code bytes if
/// the route type has them, `path_len` and the path (hash size from `path_len >> 6`). `None`
/// when the packet is too short or its `path_len` is invalid.
fn payload_off(r: &BlobRec) -> Option<usize> {
    let pkt = r.data.get(..usize::from(r.len))?;
    let header = *pkt.first()?;
    let mut i = 1;
    if matches!(
        header & PH_ROUTE_MASK,
        ROUTE_TYPE_TRANSPORT_FLOOD | ROUTE_TYPE_TRANSPORT_DIRECT
    ) {
        i += 4;
    }
    let path_len = *pkt.get(i)?;
    if !Packet::is_valid_path_len(path_len) {
        return None;
    }
    i += 1;
    i += usize::from(path_len & PATH_COUNT_MASK) * (usize::from(path_len >> PATH_SIZE_SHIFT) + 1);
    Some(i)
}

/// The advert payload after public key, timestamp and signature (the app data) of a raw packet.
/// `None` when the packet does not parse or has no app data room.
fn app_data(r: &BlobRec) -> Option<&[u8]> {
    let i = payload_off(r)?;
    r.data.get(..usize::from(r.len))?.get(i + BLOB_DATA_MIN..)
}

/// The advert's own timestamp (after the 32-byte public key), `None` when the packet does not
/// parse or is shorter than [`BLOB_DATA_MIN`].
fn advert_ts(r: &BlobRec) -> Option<u32> {
    let i = payload_off(r)? + 32;
    let b = r.data.get(..usize::from(r.len))?.get(i..i + 4)?;
    Some(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

/// Whether `new` is a replay of an older advert than the stored `old` (both must parse).
fn is_older_advert(old: &BlobRec, new: &BlobRec) -> bool {
    matches!((advert_ts(old), advert_ts(new)), (Some(o), Some(n)) if n < o)
}

/// Whether writing `new` over `old` (same key) can be skipped.
fn skip_rewrite(old: &BlobRec, new: &BlobRec) -> bool {
    old.timestamp != 0
        && new.timestamp >= old.timestamp
        && new.timestamp - old.timestamp < BLOB_MIN_REWRITE_SECS
        && matches!((app_data(old), app_data(new)), (Some(a), Some(b)) if a == b)
}

/// `putBlobByKey`: the slot `rec` goes to, the one with its key, else the one with the lowest
/// timestamp (the first one on a tie), or `None` when a same-key slot that is recent and holds
/// the same app data, or holds a newer advert (by the advert's own timestamp: a replay of an
/// older one), is to be left alone (see the module docs). The `slots` of the file are read with
/// the records in `dirty` laid over them.
///
/// # Errors
///
/// A [`StoreError`] if the file cannot be read.
async fn plan<S: Storage>(
    storage: &mut S,
    dirty: &DirtySet,
    rec: &BlobRec,
    slots: usize,
) -> Result<Option<usize>, StoreError> {
    let mut target = 0usize;
    let mut min_ts = u32::MAX;
    let mut chunk = [0u8; SCAN_SLOTS * BLOB_REC_SIZE];
    let mut first = 0usize;
    'scan: while first < slots {
        // One storage read (one littlefs mount) per SCAN_SLOTS slots, not one per slot.
        let want = (slots - first).min(SCAN_SLOTS) * BLOB_REC_SIZE;
        let got = storage
            .read(
                ADV_BLOBS_PATH,
                (first * BLOB_REC_SIZE) as u32,
                &mut chunk[..want],
            )
            .await?;
        for j in 0..want.div_ceil(BLOB_REC_SIZE) {
            let i = first + j;
            let lo = j * BLOB_REC_SIZE;
            let b = match dirty.get(i) {
                Some(r) => &r[..],
                None if got < lo + HEAD => break 'scan,
                None => &chunk[lo..lo + BLOB_REC_SIZE.min(got - lo)],
            };
            if b[KEY_OFF..KEY_OFF + 7] == rec.key {
                if let Ok(full) = <&[u8; BLOB_REC_SIZE]>::try_from(b) {
                    let old = BlobRec::from_bytes(full);
                    if skip_rewrite(&old, rec) || is_older_advert(&old, rec) {
                        return Ok(None);
                    }
                }
                target = i;
                break 'scan;
            }
            let ts = u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
            if ts < min_ts {
                min_ts = ts;
                target = i;
            }
        }
        first += SCAN_SLOTS;
    }
    Ok(Some(target))
}

/// `getBlobByKey`: the first slot holding `key`, with the records in `dirty` laid over the
/// file's. `None` when the file is missing or no slot matches; a slot whose length is out of
/// range is skipped.
///
/// # Errors
///
/// A [`StoreError`] other than [`StoreError::NotFound`] if the file cannot be read.
pub(crate) async fn get<S: Storage>(
    storage: &mut S,
    key: &BlobKey,
    dirty: &DirtySet,
) -> Result<Option<BlobRec>, StoreError> {
    let len = match storage.len(ADV_BLOBS_PATH).await {
        Ok(n) => n,
        Err(StoreError::NotFound) => return Ok(None),
        Err(e) => return Err(e),
    };
    let slots = len as usize / BLOB_REC_SIZE;
    let mut chunk = [0u8; SCAN_SLOTS * BLOB_REC_SIZE];
    let mut first = 0usize;
    while first < slots {
        let want = (slots - first).min(SCAN_SLOTS) * BLOB_REC_SIZE;
        let got = storage
            .read(
                ADV_BLOBS_PATH,
                (first * BLOB_REC_SIZE) as u32,
                &mut chunk[..want],
            )
            .await?;
        for j in 0..want / BLOB_REC_SIZE {
            let lo = j * BLOB_REC_SIZE;
            let b = match dirty.get(first + j) {
                Some(r) => r,
                None if got < lo + BLOB_REC_SIZE => continue,
                None => <&[u8; BLOB_REC_SIZE]>::try_from(&chunk[lo..lo + BLOB_REC_SIZE])
                    .map_err(|_| StoreError::Corrupt)?,
            };
            let rec = BlobRec::from_bytes(b);
            if rec.key == key.0 && rec.len != 0 && usize::from(rec.len) <= BLOB_DATA_MAX {
                return Ok(Some(rec));
            }
        }
        first += SCAN_SLOTS;
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::ram::{RamStorage, block_on};

    type Ram = RamStorage<2, 4096>;

    /// The write-at-once version of a put (what the code did before the writes were batched,
    /// and what ZephCore does), kept as the reference the batched one must equal.
    /// `putBlobByKey`: writes `rec` over the slot with its key, else over the slot with the lowest
    /// timestamp (the first one on a tie; slot 0 for a file with no whole slot). A same-key slot
    /// that is recent and holds the same app data, or holds a newer advert (by the advert's own
    /// timestamp: a replay of an older one), is left alone (see the module docs).
    ///
    /// # Errors
    ///
    /// A [`StoreError`] if the file cannot be created, read or written.
    async fn put<S: Storage>(
        storage: &mut S,
        rec: &BlobRec,
        new_file_slots: u16,
    ) -> Result<(), StoreError> {
        let len = ensure_file(storage, new_file_slots).await?;
        let slots = len as usize / BLOB_REC_SIZE;
        let mut target = 0usize;
        let mut min_ts = u32::MAX;
        let mut chunk = [0u8; SCAN_SLOTS * BLOB_REC_SIZE];
        let mut first = 0usize;
        'scan: while first < slots {
            // One storage read (one littlefs mount) per SCAN_SLOTS slots, not one per slot.
            let want = (slots - first).min(SCAN_SLOTS) * BLOB_REC_SIZE;
            let got = storage
                .read(
                    ADV_BLOBS_PATH,
                    (first * BLOB_REC_SIZE) as u32,
                    &mut chunk[..want],
                )
                .await?;
            for j in 0..want.div_ceil(BLOB_REC_SIZE) {
                let i = first + j;
                let lo = j * BLOB_REC_SIZE;
                if got < lo + HEAD {
                    break 'scan;
                }
                let b = &chunk[lo..lo + BLOB_REC_SIZE.min(got - lo)];
                if b[KEY_OFF..KEY_OFF + 7] == rec.key {
                    if let Ok(full) = <&[u8; BLOB_REC_SIZE]>::try_from(b) {
                        let old = BlobRec::from_bytes(full);
                        if skip_rewrite(&old, rec) || is_older_advert(&old, rec) {
                            return Ok(());
                        }
                    }
                    target = i;
                    break 'scan;
                }
                let ts = u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
                if ts < min_ts {
                    min_ts = ts;
                    target = i;
                }
            }
            first += SCAN_SLOTS;
        }
        let off = u32::try_from(target * BLOB_REC_SIZE).map_err(|_| StoreError::NoSpace)?;
        storage.write_at(ADV_BLOBS_PATH, off, &rec.to_bytes()).await
    }

    /// `get` with nothing changed in RAM.
    async fn get<S: Storage>(s: &mut S, key: &BlobKey) -> Result<Option<BlobRec>, StoreError> {
        super::get(s, key, &DirtySet::new()).await
    }

    fn advert(tag: u8, len: usize) -> ([u8; 32], std::vec::Vec<u8>) {
        let mut k = [tag; 32];
        k[0] = tag;
        (k, std::vec![tag; len])
    }

    fn rec(tag: u8, ts: u32, len: usize) -> BlobRec {
        let (k, d) = advert(tag, len);
        let mut r = BlobRec::EMPTY;
        r.timestamp = ts;
        r.key.copy_from_slice(&k[..7]);
        r.len = len as u8;
        r.data[..len].copy_from_slice(&d);
        r
    }

    fn slot<const F: usize, const C: usize>(s: &RamStorage<F, C>, i: usize) -> BlobRec {
        let f = s.get(ADV_BLOBS_PATH).expect("file");
        let mut b = [0u8; BLOB_REC_SIZE];
        b.copy_from_slice(&f[i * BLOB_REC_SIZE..(i + 1) * BLOB_REC_SIZE]);
        BlobRec::from_bytes(&b)
    }

    #[test]
    fn record_layout_is_zephcores() {
        let r = rec(0xAB, 0x0102_0304, 100);
        let b = r.to_bytes();
        assert_eq!(&b[..4], &[4, 3, 2, 1]);
        assert_eq!(&b[4..11], &[0xAB; 7]);
        assert_eq!(b[11], 100);
        assert_eq!(&b[12..112], &[0xAB; 100][..]);
        assert_eq!(&b[112..], &[0u8; 68][..]);
        assert_eq!(BlobRec::from_bytes(&b), r);
        // Padding is ignored on read.
        let mut c = b;
        c[178] = 9;
        c[179] = 9;
        assert_eq!(BlobRec::from_bytes(&c), r);
    }

    #[test]
    fn new_file_is_zero_filled_with_the_asked_slots() {
        let mut s = Ram::new();
        block_on(put(&mut s, &rec(1, 10, 100), 3)).unwrap();
        let f = s.get(ADV_BLOBS_PATH).unwrap();
        assert_eq!(f.len(), 3 * BLOB_REC_SIZE);
        assert_eq!(slot(&s, 0), rec(1, 10, 100));
        assert!(f[BLOB_REC_SIZE..].iter().all(|&b| b == 0));
    }

    #[test]
    fn put_replaces_same_key_else_lowest_timestamp() {
        let mut s = Ram::new();
        for (tag, ts) in [(1, 50), (2, 40), (3, 60)] {
            block_on(put(&mut s, &rec(tag, ts, 100), 3)).unwrap();
        }
        // The file was zero-filled with 3 slots: they were taken in order (empty = oldest).
        assert_eq!(slot(&s, 0).key, [1; 7]);
        assert_eq!(slot(&s, 1).key, [2; 7]);
        assert_eq!(slot(&s, 2).key, [3; 7]);
        // Same key: its own slot, whatever the timestamps.
        block_on(put(&mut s, &rec(3, 5, 101), 3)).unwrap();
        assert_eq!(slot(&s, 2), rec(3, 5, 101));
        // New key: the lowest timestamp (slot 2 now, with 5).
        block_on(put(&mut s, &rec(4, 70, 100), 3)).unwrap();
        assert_eq!(slot(&s, 2).key, [4; 7]);
        // Then slot 1 (40) is the oldest.
        block_on(put(&mut s, &rec(5, 80, 100), 3)).unwrap();
        assert_eq!(slot(&s, 1).key, [5; 7]);
        assert_eq!(s.get(ADV_BLOBS_PATH).unwrap().len(), 3 * BLOB_REC_SIZE);
    }

    #[test]
    fn existing_file_slot_count_is_its_length() {
        // A migrated file of 2 slots stays 2 slots whatever the build asks for.
        let mut s = Ram::new();
        s.put(ADV_BLOBS_PATH, &[0u8; 2 * BLOB_REC_SIZE]).unwrap();
        for tag in 1..=5 {
            block_on(put(&mut s, &rec(tag, u32::from(tag), 100), 100)).unwrap();
        }
        assert_eq!(s.get(ADV_BLOBS_PATH).unwrap().len(), 2 * BLOB_REC_SIZE);
        // Newest two survive.
        assert!(block_on(get(&mut s, &BlobKey([5; 7]))).unwrap().is_some());
        assert!(block_on(get(&mut s, &BlobKey([4; 7]))).unwrap().is_some());
        assert!(block_on(get(&mut s, &BlobKey([3; 7]))).unwrap().is_none());
        // A zero-length file has no slot: the put extends it at 0 (as ZephCore).
        s.put(ADV_BLOBS_PATH, &[]).unwrap();
        block_on(put(&mut s, &rec(9, 1, 100), 5)).unwrap();
        assert_eq!(slot(&s, 0).key, [9; 7]);
    }

    #[test]
    fn get_handles_missing_and_damaged_files() {
        let mut s = Ram::new();
        assert_eq!(block_on(get(&mut s, &BlobKey([1; 7]))), Ok(None));
        block_on(put(&mut s, &rec(1, 10, 100), 2)).unwrap();
        let got = block_on(get(&mut s, &BlobKey([1; 7]))).unwrap().unwrap();
        assert_eq!(got, rec(1, 10, 100));
        // An out-of-range length is not trusted.
        let mut bad = rec(2, 11, 100).to_bytes();
        bad[LEN_OFF] = 200;
        block_on(s.write_at(ADV_BLOBS_PATH, BLOB_REC_SIZE as u32, &bad)).unwrap();
        assert_eq!(block_on(get(&mut s, &BlobKey([2; 7]))), Ok(None));
        // A partial trailing record is ignored.
        let mut f = s.get(ADV_BLOBS_PATH).unwrap().to_vec();
        f.extend_from_slice(&[1; 50]);
        s.put(ADV_BLOBS_PATH, &f).unwrap();
        assert_eq!(block_on(get(&mut s, &BlobKey([7; 7]))), Ok(None));
        // Read errors are errors.
        s.fail_reads = true;
        assert_eq!(block_on(get(&mut s, &BlobKey([1; 7]))), Err(StoreError::Io));
    }

    #[test]
    fn put_errors_are_reported() {
        let mut s = Ram::new();
        s.fail_writes = 1;
        assert_eq!(
            block_on(put(&mut s, &rec(1, 1, 100), 2)),
            Err(StoreError::Io)
        );
        // Full volume: a file that cannot be created.
        let mut tiny = RamStorage::<1, 100>::new();
        assert_eq!(
            block_on(put(&mut tiny, &rec(1, 1, 100), 2)),
            Err(StoreError::NoSpace)
        );
    }

    #[test]
    fn queue_checks_sizes_coalesces_and_has_depth_four() {
        let mut q = PutQueue::new();
        let (k, d) = advert(1, 120);
        assert!(!q.push(&k[..6], &d, 1), "short key");
        assert!(!q.push(&k, &d[..BLOB_DATA_MIN - 1], 1), "too short");
        assert!(!q.push(&k, &[1; BLOB_DATA_MAX + 1], 1), "too long");
        assert!(q.is_empty());
        assert!(q.push(&k, &d[..BLOB_DATA_MIN], 1), "boundary: shortest");
        assert!(
            q.push(&k, &[2; BLOB_DATA_MAX], 2),
            "boundary: longest, same key"
        );
        assert_eq!(q.len, 1, "a repeat of a queued key replaces it");
        for t in 2..=4u8 {
            assert!(q.push(&advert(t, 120).0, &d, 3));
        }
        assert!(!q.push(&advert(5, 120).0, &d, 3), "full of other keys");
        assert!(
            q.push(&advert(3, 120).0, &d, 9),
            "but a queued key still updates"
        );
        let first = q.pop().unwrap();
        assert_eq!(first.timestamp, 2);
        assert_eq!(first.len as usize, BLOB_DATA_MAX);
    }

    /// A flood advert: header, path_len 0, 100 bytes of key/ts/sig, then `app`.
    fn adv(tag: u8, ts: u32, app: &[u8]) -> BlobRec {
        let mut r = BlobRec::EMPTY;
        r.timestamp = ts;
        r.key = [tag; 7];
        let mut pkt = std::vec![0x11u8, 0];
        pkt.extend_from_slice(&[tag; BLOB_DATA_MIN]);
        pkt.extend_from_slice(app);
        r.len = pkt.len() as u8;
        r.data[..pkt.len()].copy_from_slice(&pkt);
        r
    }

    fn put_pair(first: BlobRec, second: BlobRec) -> (Ram, BlobRec) {
        let mut s = Ram::new();
        block_on(put(&mut s, &first, 3)).unwrap();
        block_on(put(&mut s, &second, 3)).unwrap();
        let got = slot(&s, 0);
        (s, got)
    }

    #[test]
    fn rewrite_skipped_within_interval_when_app_data_same() {
        let (_, got) = put_pair(adv(1, 1000, b"abc"), adv(1, 1000 + 3599, b"abc"));
        assert_eq!(got.timestamp, 1000);
    }

    #[test]
    fn rewrite_when_app_data_changed() {
        let (_, got) = put_pair(adv(1, 1000, b"abc"), adv(1, 1010, b"abd"));
        assert_eq!(got.timestamp, 1010);
        let (_, got) = put_pair(adv(1, 1000, b"abc"), adv(1, 1010, b"abcd"));
        assert_eq!(got.timestamp, 1010);
    }

    #[test]
    fn rewrite_after_interval_backwards_clock_or_unset() {
        let (_, got) = put_pair(adv(1, 1000, b"abc"), adv(1, 1000 + 3600, b"abc"));
        assert_eq!(got.timestamp, 4600);
        let (_, got) = put_pair(adv(1, 1000, b"abc"), adv(1, 999, b"abc"));
        assert_eq!(got.timestamp, 999);
        // Stored 0 is an empty/unset slot: always written.
        let (_, got) = put_pair(adv(1, 0, b"abc"), adv(1, 5, b"abc"));
        assert_eq!(got.timestamp, 5);
    }

    #[test]
    fn rewrite_when_stored_record_does_not_parse() {
        let mut bad = adv(1, 1000, b"abc");
        bad.data[1] = 0xC0;
        let (_, got) = put_pair(bad, adv(1, 1010, b"abc"));
        assert_eq!(got.timestamp, 1010);
    }

    #[test]
    fn app_data_follows_path_and_transport_codes() {
        let mut r = adv(1, 1, b"xyz");
        assert_eq!(app_data(&r), Some(&b"xyz"[..]));
        // Two 2-byte hashes in the path.
        let mut pkt = std::vec![0x11u8, 0x42, 9, 9, 9, 9];
        pkt.extend_from_slice(&[0; BLOB_DATA_MIN]);
        pkt.extend_from_slice(b"xyz");
        r.len = pkt.len() as u8;
        r.data[..pkt.len()].copy_from_slice(&pkt);
        assert_eq!(app_data(&r), Some(&b"xyz"[..]));
        // Transport flood: 4 code bytes.
        let mut pkt = std::vec![0x10u8, 1, 2, 3, 4, 0];
        pkt.extend_from_slice(&[0; BLOB_DATA_MIN]);
        pkt.extend_from_slice(b"xyz");
        r.len = pkt.len() as u8;
        r.data[..pkt.len()].copy_from_slice(&pkt);
        assert_eq!(app_data(&r), Some(&b"xyz"[..]));
        // No app data at all.
        assert_eq!(app_data(&adv(1, 1, b"")), Some(&b""[..]));
        r.len = 10;
        assert_eq!(app_data(&r), None);
    }

    /// An advert with the given advert timestamp (bytes 32..36 of the payload) and a path.
    fn adv_at(tag: u8, stored: u32, advert_ts: u32, hdr: &[u8], app: &[u8]) -> BlobRec {
        let mut r = BlobRec::EMPTY;
        r.timestamp = stored;
        r.key = [tag; 7];
        let mut pkt = hdr.to_vec();
        let mut body = [tag; BLOB_DATA_MIN];
        body[32..36].copy_from_slice(&advert_ts.to_le_bytes());
        pkt.extend_from_slice(&body);
        pkt.extend_from_slice(app);
        r.len = pkt.len() as u8;
        r.data[..pkt.len()].copy_from_slice(&pkt);
        r
    }

    #[test]
    fn advert_ts_follows_transport_codes_and_multibyte_paths() {
        assert_eq!(advert_ts(&adv_at(1, 1, 77, &[0x11, 0], b"")), Some(77));
        // Transport flood: 4 code bytes, then path_len 0.
        assert_eq!(
            advert_ts(&adv_at(1, 1, 78, &[0x10, 1, 2, 3, 4, 0], b"")),
            Some(78)
        );
        // Two 3-byte hashes (path_len = 2 | (2 << 6)).
        assert_eq!(
            advert_ts(&adv_at(1, 1, 79, &[0x11, 0x82, 9, 9, 9, 9, 9, 9], b"x")),
            Some(79)
        );
        // Transport route with a 2-byte-hash path.
        assert_eq!(
            advert_ts(&adv_at(1, 1, 80, &[0x10, 1, 2, 3, 4, 0x41, 9, 9], b"")),
            Some(80)
        );
        // Too short for a timestamp.
        let mut r = adv_at(1, 1, 5, &[0x11, 0], b"");
        r.len = 20;
        assert_eq!(advert_ts(&r), None);
    }

    #[test]
    fn older_advert_is_skipped_newer_and_equal_are_written() {
        let h = [0x11u8, 0];
        let (_, got) = put_pair(
            adv_at(1, 1000, 500, &h, b"a"),
            adv_at(1, 9999, 499, &h, b"b"),
        );
        assert_eq!((got.timestamp, advert_ts(&got)), (1000, Some(500)));
        let (_, got) = put_pair(
            adv_at(1, 1000, 500, &h, b"a"),
            adv_at(1, 9999, 501, &h, b"b"),
        );
        assert_eq!((got.timestamp, advert_ts(&got)), (9999, Some(501)));
        let (_, got) = put_pair(
            adv_at(1, 1000, 500, &h, b"a"),
            adv_at(1, 9999, 500, &h, b"b"),
        );
        assert_eq!(got.timestamp, 9999);
    }

    #[test]
    fn older_advert_skip_works_through_transport_route_and_wide_hashes() {
        let old = adv_at(
            1,
            1000,
            500,
            &[0x10, 1, 2, 3, 4, 0x82, 9, 9, 9, 9, 9, 9],
            b"a",
        );
        let new = adv_at(1, 9999, 400, &[0x11, 0x41, 7, 7], b"b");
        let (_, got) = put_pair(old, new);
        assert_eq!(got.timestamp, 1000);
    }

    #[test]
    fn new_key_always_writes() {
        let mut s = Ram::new();
        block_on(put(&mut s, &adv(1, 1000, b"abc"), 3)).unwrap();
        block_on(put(&mut s, &adv(2, 1001, b"abc"), 3)).unwrap();
        assert_eq!(slot(&s, 1).key, [2; 7]);
    }

    // ---- batching ----------------------------------------------------------------------

    /// A big enough store for a 100-slot file.
    type Big = RamStorage<2, 20_000>;

    /// A valid flood advert from `key` carrying advert timestamp `ats` and `app` data.
    fn pkt(key: u8, ats: u32, app: &[u8]) -> std::vec::Vec<u8> {
        let mut body = [key; BLOB_DATA_MIN];
        body[32..36].copy_from_slice(&ats.to_le_bytes());
        let mut p = std::vec![0x11u8, 0];
        p.extend_from_slice(&body);
        p.extend_from_slice(app);
        p
    }

    fn key7(key: u8) -> [u8; 7] {
        [key; 7]
    }

    fn rec_of(key: u8, stored: u32, data: &[u8]) -> BlobRec {
        let mut r = BlobRec::EMPTY;
        r.timestamp = stored;
        r.key = key7(key);
        r.len = data.len() as u8;
        r.data[..data.len()].copy_from_slice(data);
        r
    }

    /// A small deterministic generator (xorshift64*).
    struct Rnd(u64);
    impl Rnd {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;
            self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
        }
        fn below(&mut self, n: u64) -> u64 {
            self.next() % n
        }
    }

    /// One random put: a key of `keys`, a clock that mostly moves on (sometimes back), an advert
    /// timestamp that mostly moves on (sometimes back: a replay), one of three app data, and now
    /// and then a packet that does not parse.
    fn random_put(r: &mut Rnd, keys: u64, now: &mut u32, ats: &mut [u32]) -> BlobRec {
        let key = (r.below(keys) + 1) as u8;
        *now = match r.below(10) {
            0 => now.saturating_sub(r.below(500) as u32),
            1..=3 => *now + r.below(10) as u32,
            _ => *now + r.below(4000) as u32,
        };
        let a = &mut ats[usize::from(key)];
        *a = match r.below(8) {
            0 => a.saturating_sub(1 + r.below(50) as u32),
            1 => *a,
            _ => *a + r.below(5000) as u32,
        };
        let app: &[u8] = [&b"alpha"[..], b"beta-name", b""][r.below(3) as usize];
        let mut data = pkt(key, *a, app);
        if r.below(25) == 0 {
            data[1] = 0xC0; // an invalid path length
        }
        rec_of(key, *now, &data)
    }

    /// The file after a long random run equals the one the write-at-once code leaves, put by
    /// put, and a reader sees the same records all along.
    fn equivalence(slots: u16, keys: u64, seed: u64, flush_every: u64) {
        let mut old = Big::new();
        let mut new = Big::new();
        let mut blobs = AdvBlobs::new();
        let mut r = Rnd(seed);
        let (mut now, mut ats) = (1_000_000u32, [5_000u32; 256]);
        let mut early = 0;
        for step in 0..1500u64 {
            let rec = random_put(&mut r, keys, &mut now, &mut ats);
            block_on(put(&mut old, &rec, slots)).unwrap();
            assert!(blobs.push(
                &rec.key,
                &rec.data[..usize::from(rec.len)],
                rec.timestamp,
                0
            ));
            let writes = new.writes;
            block_on(blobs.save(&mut new, slots)).unwrap();
            // Only a full set or an asked flush writes (the first save also creates the file).
            if step > 0 && new.writes != writes {
                early += 1;
            }
            if flush_every != 0 && r.below(flush_every) == 0 {
                assert!(blobs.request_flush(false) || !blobs.is_pending());
                block_on(blobs.save(&mut new, slots)).unwrap();
            }
            if step % 37 == 0 {
                for k in 1..=keys as u8 {
                    let want = block_on(get(&mut old, &BlobKey(key7(k)))).unwrap();
                    let seen = block_on(super::get(&mut new, &BlobKey(key7(k)), blobs.dirty()));
                    assert_eq!(seen.unwrap(), want, "reader, key {k}, step {step}");
                }
            }
        }
        assert!(blobs.request_flush(false) || !blobs.is_pending());
        block_on(blobs.save(&mut new, slots)).unwrap();
        assert!(blobs.dirty().is_empty());
        let (o, n) = (
            old.get(ADV_BLOBS_PATH).unwrap(),
            new.get(ADV_BLOBS_PATH).unwrap(),
        );
        assert_eq!(o.len(), usize::from(slots) * BLOB_REC_SIZE);
        assert!(o == n, "the files differ (slots {slots}, seed {seed})");
        // Far fewer writes than puts; the old code wrote on most of them.
        std::println!(
            "{slots} slots: old {} writes, new {} ({early} early)",
            old.writes,
            new.writes
        );
        assert!(
            new.writes * 4 < old.writes,
            "{} vs {}",
            new.writes,
            old.writes
        );
    }

    #[test]
    fn batched_file_equals_write_at_once_20_slots() {
        // 45 keys over 20 slots: evictions all the time. Flushed only when the set is full,
        // and (second run) also at random times.
        equivalence(20, 45, 1, 0);
        equivalence(20, 45, 2, 40);
        // Fewer keys than slots: the slot of a key is stable.
        equivalence(20, 12, 3, 0);
    }

    #[test]
    fn batched_file_equals_write_at_once_100_slots() {
        equivalence(100, 200, 4, 0);
        equivalence(100, 200, 5, 60);
        equivalence(100, 70, 6, 0);
    }

    #[test]
    fn a_file_with_no_whole_slot_behaves_as_before() {
        // Zero-length file: the first put extends it at slot 0 (see the old test); a second put
        // of the same key meets that record before it is written.
        let mut old = Ram::new();
        let mut new = Ram::new();
        old.put(ADV_BLOBS_PATH, &[]).unwrap();
        new.put(ADV_BLOBS_PATH, &[]).unwrap();
        let mut blobs = AdvBlobs::new();
        let h = [0x11u8, 0];
        let seq = [
            adv_at(1, 1000, 500, &h, b"abc"),
            adv_at(1, 1100, 500, &h, b"abc"),
            adv_at(1, 1200, 499, &h, b"x"),
            adv_at(2, 1300, 600, &h, b"abc"),
        ];
        for r in &seq {
            block_on(put(&mut old, r, 5)).unwrap();
            assert!(blobs.push(&r.key, &r.data[..usize::from(r.len)], r.timestamp, 0));
            block_on(blobs.save(&mut new, 5)).unwrap();
            let k = BlobKey(r.key);
            assert_eq!(
                block_on(super::get(&mut new, &k, blobs.dirty())),
                block_on(get(&mut old, &k))
            );
        }
        assert!(blobs.request_flush(false));
        block_on(blobs.save(&mut new, 5)).unwrap();
        assert_eq!(old.get(ADV_BLOBS_PATH), new.get(ADV_BLOBS_PATH));
        assert_eq!(slot(&new, 0).key, [2; 7]);
    }

    #[test]
    fn puts_change_ram_and_one_flush_writes_them_all() {
        let mut s = Ram::new();
        let mut b = AdvBlobs::new();
        for t in 1..=6u8 {
            let r = rec_of(t, 100 + u32::from(t), &pkt(t, 10, b"n"));
            assert!(b.push(&r.key, &r.data[..usize::from(r.len)], r.timestamp, 0));
            block_on(b.save(&mut s, 20)).unwrap();
        }
        // The creation of the zero file is the only write so far.
        assert_eq!(s.writes, 1);
        assert!(b.is_pending() && !b.dirty().is_empty());
        let file = s.get(ADV_BLOBS_PATH).unwrap();
        assert!(file.iter().all(|&x| x == 0), "nothing reached the file");
        assert!(b.request_flush(false));
        block_on(b.save(&mut s, 20)).unwrap();
        assert_eq!(s.writes, 2, "six records, one pass");
        assert!(!b.is_pending());
        for t in 1..=6u8 {
            assert_eq!(slot(&s, usize::from(t) - 1).key, [t; 7]);
        }
        // Nothing changed: asking again writes nothing.
        assert!(!b.request_flush(false));
        block_on(b.save(&mut s, 20)).unwrap();
        assert_eq!(s.writes, 2);
    }

    #[test]
    fn a_skipped_put_leaves_nothing_to_write() {
        let mut s = Ram::new();
        let mut b = AdvBlobs::new();
        let r = rec_of(1, 1000, &pkt(1, 10, b"n"));
        let again = rec_of(1, 1500, &pkt(1, 11, b"n"));
        for r in [&r, &again] {
            assert!(b.push(&r.key, &r.data[..usize::from(r.len)], r.timestamp, 0));
            block_on(b.save(&mut s, 20)).unwrap();
        }
        assert!(b.request_flush(false));
        block_on(b.save(&mut s, 20)).unwrap();
        assert_eq!(
            slot(&s, 0).timestamp,
            1000,
            "the second was within the hour"
        );
        assert_eq!(s.writes, 2);
    }

    #[test]
    fn the_flush_comes_a_set_time_after_the_first_put_and_not_before() {
        let mut b = AdvBlobs::new();
        assert_eq!(b.deadline(), None);
        assert!(!b.take_due(0), "nothing scheduled");
        let d = pkt(1, 1, b"n");
        let t0 = u32::MAX - 1000; // the ms clock wraps in the interval
        assert!(b.push(&key7(1), &d, 5, t0));
        let due = t0.wrapping_add(BLOB_FLUSH_MS);
        assert_eq!(b.deadline(), Some(due));
        // A later put does not push the time out.
        assert!(b.push(&key7(2), &d, 6, t0.wrapping_add(60_000)));
        assert_eq!(b.deadline(), Some(due));
        assert!(!b.take_due(due.wrapping_sub(1)));
        assert!(b.take_due(due), "the queued puts are pending: write");
        assert_eq!(b.deadline(), None);
        // Due with nothing to write: scheduled time dropped, no write asked for.
        let mut idle = AdvBlobs::new();
        idle.retry_at(0, 10);
        assert!(!idle.take_due(10));
        assert_eq!(idle.deadline(), None);
    }

    #[test]
    fn a_full_set_is_written_at_once_and_the_put_still_lands() {
        let mut s = Big::new();
        let mut b = AdvBlobs::new();
        for t in 1..=BLOB_DIRTY_SLOTS as u8 + 1 {
            let r = rec_of(t, 100, &pkt(t, 10, b"n"));
            assert!(b.push(&r.key, &r.data[..usize::from(r.len)], r.timestamp, 0));
            block_on(b.save(&mut s, 100)).unwrap();
            let expect = if usize::from(t) <= BLOB_DIRTY_SLOTS {
                1
            } else {
                2
            };
            assert_eq!(s.writes, expect, "put {t}");
        }
        // The one that found the set full is the only record held now.
        assert!(!b.dirty().is_empty());
        assert_eq!(b.dirty().len(), 1);
        assert_eq!(slot(&s, 0).key, [1; 7]);
        let last = BlobKey(key7(BLOB_DIRTY_SLOTS as u8 + 1));
        assert!(
            block_on(super::get(&mut s, &last, b.dirty()))
                .unwrap()
                .is_some()
        );
        assert!(
            block_on(get(&mut s, &last)).unwrap().is_none(),
            "not in the file yet"
        );
    }

    #[test]
    fn readers_see_what_the_file_does_not_hold_yet() {
        let mut s = Ram::new();
        let mut b = AdvBlobs::new();
        let first = rec_of(1, 100, &pkt(1, 10, b"old"));
        let second = rec_of(1, 9000, &pkt(1, 20, b"new"));
        assert!(b.push(&first.key, &first.data[..usize::from(first.len)], 100, 0));
        block_on(b.save(&mut s, 20)).unwrap();
        let k = BlobKey(key7(1));
        assert_eq!(
            block_on(super::get(&mut s, &k, b.dirty())).unwrap(),
            Some(first)
        );
        assert!(block_on(get(&mut s, &k)).unwrap().is_none());
        // After a write, a newer advert of the same key shows over the file's.
        assert!(b.request_flush(false));
        block_on(b.save(&mut s, 20)).unwrap();
        assert!(b.push(
            &second.key,
            &second.data[..usize::from(second.len)],
            9000,
            0
        ));
        block_on(b.save(&mut s, 20)).unwrap();
        assert_eq!(
            block_on(super::get(&mut s, &k, b.dirty())).unwrap(),
            Some(second)
        );
        assert_eq!(block_on(get(&mut s, &k)).unwrap(), Some(first));
        // A read error is an error, a missing file is no advert.
        s.fail_reads = true;
        assert_eq!(
            block_on(super::get(&mut s, &k, b.dirty())),
            Err(StoreError::Io)
        );
        assert_eq!(
            block_on(super::get(&mut Ram::new(), &k, b.dirty())),
            Ok(None)
        );
    }

    #[test]
    fn a_failed_write_keeps_the_records_and_backs_off() {
        let mut s = Big::new();
        let mut b = AdvBlobs::new();
        for t in 1..=3u8 {
            let r = rec_of(t, 100, &pkt(t, 10, b"n"));
            assert!(b.push(&r.key, &r.data[..usize::from(r.len)], 100, 0));
            block_on(b.save(&mut s, 20)).unwrap();
        }
        assert!(b.request_flush(false));
        s.fail_writes = 1;
        assert_eq!(block_on(b.save(&mut s, 20)), Err(StoreError::Io));
        assert!(!b.dirty().is_empty(), "still held for the retry");
        assert!(slot(&s, 0).key != [1; 7], "the file is as it was");
        // The role is told once, and schedules the retry.
        assert!(b.failed());
        assert_eq!(b.take_failed(), Some(false));
        assert_eq!(b.take_failed(), None);
        b.retry_at(5_000, 60_000);
        assert_eq!(b.deadline(), Some(65_000));
        // Until then no early write is asked for (a halt may still try).
        assert!(!b.request_flush(false));
        assert!(b.request_flush(true));
        block_on(b.save(&mut s, 20)).unwrap();
        assert!(b.dirty().is_empty());
        for t in 1..=3u8 {
            assert_eq!(slot(&s, usize::from(t) - 1).key, [t; 7]);
        }
        // A full volume is reported as such.
        let r = rec_of(9, 100, &pkt(9, 10, b"n"));
        assert!(b.push(&r.key, &r.data[..usize::from(r.len)], 100, 0));
        block_on(b.save(&mut s, 20)).unwrap();
        assert!(b.request_flush(false));
        let mut tiny = RamStorage::<1, 100>::new();
        tiny.put(ADV_BLOBS_PATH, &[0; 20]).unwrap();
        assert_eq!(block_on(b.save(&mut tiny, 20)), Err(StoreError::NoSpace));
        assert_eq!(b.take_failed(), Some(true));
    }

    #[test]
    fn a_failing_write_does_not_retry_per_advert_when_the_set_is_full() {
        let mut s = Big::new();
        let mut b = AdvBlobs::new();
        for t in 1..=BLOB_DIRTY_SLOTS as u8 {
            let r = rec_of(t, 100, &pkt(t, 10, b"n"));
            assert!(b.push(&r.key, &r.data[..usize::from(r.len)], 100, 0));
            block_on(b.save(&mut s, 100)).unwrap();
        }
        // The next one finds the set full and the write fails: it is dropped, the rest kept.
        s.fail_writes = 1;
        let r = rec_of(100, 100, &pkt(100, 10, b"n"));
        assert!(b.push(&r.key, &r.data[..usize::from(r.len)], 100, 0));
        assert_eq!(block_on(b.save(&mut s, 100)), Err(StoreError::Io));
        assert_eq!(b.dirty().len(), BLOB_DIRTY_SLOTS);
        // While backing off, the following ones are dropped without touching the flash.
        let writes = s.writes;
        for t in 101..=110u8 {
            let r = rec_of(t, 100, &pkt(t, 10, b"n"));
            assert!(b.push(&r.key, &r.data[..usize::from(r.len)], 100, 0));
            assert_eq!(block_on(b.save(&mut s, 100)), Err(StoreError::Io));
        }
        assert_eq!(s.writes, writes);
        assert_eq!(b.dirty().len(), BLOB_DIRTY_SLOTS);
        // Once the backoff ran out (the retry), a write goes through and puts land again.
        b.retry_at(0, 10);
        assert!(b.take_due(10));
        block_on(b.save(&mut s, 100)).unwrap();
        assert!(b.dirty().is_empty());
        assert!(b.push(&key7(120), &pkt(120, 10, b"n"), 100, 0));
        block_on(b.save(&mut s, 100)).unwrap();
        assert_eq!(b.dirty().len(), 1);
    }

    #[test]
    fn discard_drops_queue_and_records() {
        let mut s = Ram::new();
        let mut b = AdvBlobs::new();
        assert!(b.push(&key7(1), &pkt(1, 10, b"n"), 5, 0));
        block_on(b.save(&mut s, 20)).unwrap();
        assert!(b.push(&key7(2), &pkt(2, 10, b"n"), 5, 0));
        assert!(b.is_pending());
        b.discard();
        assert!(!b.is_pending() && !b.has_queued() && b.deadline().is_none());
        assert!(!b.request_flush(true));
    }

    #[test]
    fn an_idle_state_is_all_zero_bytes() {
        // It sits in the role's static, which must stay in .bss: every field zero.
        let b = AdvBlobs::new();
        assert!(!b.armed && !b.force && !b.backoff && !b.failed && !b.no_space);
        assert_eq!((b.flush_at, b.dirty.n, b.puts.len), (0, 0, 0));
        assert!(b.dirty.slot.iter().all(|&s| s == 0));
        assert!(b.dirty.rec.iter().flatten().all(|&x| x == 0));
        assert!(b.puts.items.iter().all(|p| p.timestamp == 0 && p.len == 0));
    }
}
