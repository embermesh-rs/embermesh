//! `adv_blobs`: the last raw signed advert of each contact, kept for `CMD_SHARE_CONTACT` and
//! `CMD_EXPORT_CONTACT` (ZephCore `ZephyrDataStore` `BlobRec`, `getBlobByKey`, `putBlobByKey`;
//! decisions 57 and 83; P4-DESIGN section 5).
//!
//! The file is an array of 180-byte records (little-endian) and is written in place, one record
//! per advert:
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
//! timestamp taken at that moment and written when the role reports
//! [`SaveMask::BLOBS`](crate::effects::SaveMask::BLOBS); a read for share/export is requested
//! through [`Effects::blob_read`](crate::effects::Effects::blob_read) and answered by
//! [`Persist::load_blob`](crate::role::Persist::load_blob).

use meshcore::consts::{
    PATH_COUNT_MASK, PATH_SIZE_SHIFT, PH_ROUTE_MASK, ROUTE_TYPE_TRANSPORT_DIRECT,
    ROUTE_TYPE_TRANSPORT_FLOOD,
};
use meshcore::packet::Packet;

use crate::effects::BlobKey;
use crate::storage::{Storage, StoreError, WriteSource};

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

    /// Writes every queued put to the file, oldest first. A put that fails is dropped (the
    /// advert comes again) and the first error is returned after the rest were tried.
    pub(crate) async fn flush<S: Storage>(
        &mut self,
        storage: &mut S,
        new_file_slots: u16,
    ) -> Result<(), StoreError> {
        let mut first = None;
        while let Some(p) = self.pop() {
            if let Err(e) = put(storage, &p.rec(), new_file_slots).await {
                first.get_or_insert(e);
            }
        }
        first.map_or(Ok(()), Err)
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

/// `putBlobByKey`: writes `rec` over the slot with its key, else over the slot with the lowest
/// timestamp (the first one on a tie; slot 0 for a file with no whole slot). A same-key slot
/// that is recent and holds the same app data, or holds a newer advert (by the advert's own
/// timestamp: a replay of an older one), is left alone (see the module docs).
///
/// # Errors
///
/// A [`StoreError`] if the file cannot be created, read or written.
pub async fn put<S: Storage>(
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

/// `getBlobByKey`: the first slot holding `key`. `None` when the file is missing or no slot
/// matches; a slot whose length is out of range is skipped.
///
/// # Errors
///
/// A [`StoreError`] other than [`StoreError::NotFound`] if the file cannot be read.
pub async fn get<S: Storage>(
    storage: &mut S,
    key: &BlobKey,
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
        let (recs, _) = chunk[..got].as_chunks::<BLOB_REC_SIZE>();
        for b in recs {
            let rec = BlobRec::from_bytes(b);
            if rec.key == key.0 && rec.len != 0 && usize::from(rec.len) <= BLOB_DATA_MAX {
                return Ok(Some(rec));
            }
        }
        if got < want {
            break;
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

    fn slot(s: &Ram, i: usize) -> BlobRec {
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

    #[test]
    fn flush_writes_in_order_and_drops_failures() {
        let mut s = Ram::new();
        let mut q = PutQueue::new();
        for t in 1..=3u8 {
            let (k, d) = advert(t, 120);
            assert!(q.push(&k, &d, u32::from(t) * 10));
        }
        block_on(q.flush(&mut s, 5)).unwrap();
        assert!(q.is_empty());
        assert_eq!(slot(&s, 0).timestamp, 10);
        assert_eq!(slot(&s, 2).timestamp, 30);
        // The file exists, so a failing write errors and the put is gone.
        let (k, d) = advert(7, 120);
        assert!(q.push(&k, &d, 70));
        s.fail_writes = 1;
        assert_eq!(block_on(q.flush(&mut s, 5)), Err(StoreError::Io));
        assert!(q.is_empty());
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
}
