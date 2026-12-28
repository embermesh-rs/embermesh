//! In-memory [`Storage`] for host tests and `em-host`: fixed capacity, no heap.

use core::future::Future;
use core::pin::pin;
use core::task::{Context, Poll, Waker};

use zeroize::Zeroize;

use super::{
    DEFAULT_BLOCK_SIZE, FreeBlocks, Patch, Storage, StorageUsage, StoreError, WriteSource,
};

/// Longest path a [`RamStorage`] file can have.
pub const RAM_PATH_MAX: usize = 40;

/// Longest file that takes no block of its own (littlefs keeps such a file in its directory).
const INLINE_MAX: usize = 64;

/// Blocks a file of `len` bytes takes.
const fn blocks(len: usize) -> usize {
    if len <= INLINE_MAX {
        0
    } else {
        len.div_ceil(DEFAULT_BLOCK_SIZE as usize)
    }
}

struct Slot<const CAP: usize> {
    path: [u8; RAM_PATH_MAX],
    path_len: usize,
    len: usize,
    data: [u8; CAP],
}

impl<const CAP: usize> Slot<CAP> {
    const EMPTY: Self = Self {
        path: [0; RAM_PATH_MAX],
        path_len: 0,
        len: 0,
        data: [0; CAP],
    };

    fn matches(&self, path: &str) -> bool {
        self.path_len != 0 && self.path.get(..self.path_len) == Some(path.as_bytes())
    }
}

/// Fixed-capacity in-memory file store: at most `FILES` files of at most `CAP` bytes each.
///
/// Directories do not exist; a path is just a name. A write goes to a staging buffer first and
/// replaces the file only when the source finished, so a failed write keeps the old contents.
pub struct RamStorage<const FILES: usize = 12, const CAP: usize = 6144> {
    slots: [Slot<CAP>; FILES],
    staging: [u8; CAP],
    /// Fail the next `n` calls of [`Storage::write_atomic`] with [`StoreError::Io`].
    pub fail_writes: u32,
    /// Fail every [`Storage::write_atomic`] to this path with [`StoreError::Io`].
    pub fail_path: Option<&'static str>,
    /// Asking for this file's length fails.
    pub fail_len: Option<&'static str>,
    /// Asking for this file's length fails with [`StoreError::Io`] once, then works again.
    pub fail_len_once: Option<&'static str>,
    /// Fail every [`Storage::read`] with [`StoreError::Io`] while set.
    pub fail_reads: bool,
    /// Make the next [`Storage::write_in_place`] fail with [`StoreError::Io`] after this many
    /// bytes were written (leaves the new prefix over the old tail, like a power cut).
    pub fail_in_place_after: Option<usize>,
    /// Number of completed [`Storage::write_atomic`] and [`Storage::write_in_place`] calls.
    pub writes: u32,
    /// Number of mutating calls made so far ([`Storage::write_atomic`],
    /// [`Storage::write_in_place`], [`Storage::write_at`], [`Storage::patch_file`],
    /// [`Storage::truncate`], [`Storage::remove`]), refused ones included.
    pub ops: u32,
    /// Power-cut model: every mutating call whose index (the value [`Self::ops`] had when it
    /// started) is at or above this fails with [`StoreError::Io`] and changes nothing.
    pub cut_at_op: Option<u32>,
    /// Only the mutating call with this index (as [`Self::cut_at_op`]) fails, with
    /// [`StoreError::Io`], and changes nothing; the later ones work again.
    pub fail_at_op: Option<u32>,
    /// The [`Storage::write_atomic`] or [`Storage::remove`] with this index does its work and
    /// reports [`StoreError::Io`] all the same.
    pub late_error_at_op: Option<u32>,
    /// Fail the next `n` calls of [`Storage::read`] with [`StoreError::Io`].
    pub fail_next_reads: u32,
    /// [`Storage::write_atomic`] and [`Storage::remove`] report success and change nothing, like
    /// a volume that is not trusted and discards its writes.
    pub discard_writes: bool,
    /// Size of the volume in blocks of 4 KiB. A file takes whole blocks, but one of up to 64 bytes
    /// takes none; directories take none either. [`Storage::free_blocks`] reports what is left,
    /// and a write that needs more fails with [`StoreError::NoSpace`]; a file that is replaced
    /// needs room for both copies. `None` (the default): no limit.
    pub volume_blocks: Option<u32>,
    /// Number of times [`Storage::format`] ran.
    pub formats: u32,
    /// Path for which [`Storage::atomic_replace_preferred`] answers true (empty: every path).
    /// `None` (the default) models a volume that cannot hold two copies.
    pub atomic_preferred: Option<&'static str>,
    /// Answer of [`Storage::unmountable`]: models a volume holding another firmware's data.
    pub unmountable: bool,
}

impl<const FILES: usize, const CAP: usize> Default for RamStorage<FILES, CAP> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const FILES: usize, const CAP: usize> core::fmt::Debug for RamStorage<FILES, CAP> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("RamStorage")
            .field(
                "files",
                &self.slots.iter().filter(|s| s.path_len != 0).count(),
            )
            .field("writes", &self.writes)
            .finish_non_exhaustive()
    }
}

impl<const FILES: usize, const CAP: usize> RamStorage<FILES, CAP> {
    /// An empty store.
    pub const fn new() -> Self {
        Self {
            slots: [Slot::<CAP>::EMPTY; FILES],
            staging: [0; CAP],
            fail_writes: 0,
            fail_path: None,
            fail_len: None,
            fail_len_once: None,
            fail_reads: false,
            fail_in_place_after: None,
            writes: 0,
            ops: 0,
            cut_at_op: None,
            fail_at_op: None,
            late_error_at_op: None,
            fail_next_reads: 0,
            discard_writes: false,
            volume_blocks: None,
            formats: 0,
            atomic_preferred: None,
            unmountable: false,
        }
    }

    /// Counts one mutating call; true if the power-cut model or [`Self::fail_at_op`] refuses it.
    fn cut(&mut self) -> bool {
        let op = self.ops;
        self.ops = self.ops.saturating_add(1);
        self.cut_at_op.is_some_and(|k| op >= k) || self.fail_at_op == Some(op)
    }

    /// Blocks not in use; no limit counts as very many.
    fn free(&self) -> usize {
        let used: usize = self.slots.iter().map(|s| blocks(s.len)).sum();
        self.volume_blocks
            .map_or(usize::MAX, |t| (t as usize).saturating_sub(used))
    }

    fn find(&self, path: &str) -> Option<usize> {
        self.slots.iter().position(|s| s.matches(path))
    }

    /// The contents of `path`, if it exists.
    pub fn get(&self, path: &str) -> Option<&[u8]> {
        let s = &self.slots[self.find(path)?];
        Some(&s.data[..s.len])
    }

    /// Creates or replaces `path` with `data` (test setup; bypasses fault injection).
    ///
    /// # Errors
    ///
    /// [`StoreError::NoSpace`] if the path is too long, `data` exceeds `CAP` or no slot is free.
    pub fn put(&mut self, path: &str, data: &[u8]) -> Result<(), StoreError> {
        if path.len() > RAM_PATH_MAX || data.len() > CAP {
            return Err(StoreError::NoSpace);
        }
        let idx = match self.find(path) {
            Some(i) => i,
            None => self
                .slots
                .iter()
                .position(|s| s.path_len == 0)
                .ok_or(StoreError::NoSpace)?,
        };
        let s = &mut self.slots[idx];
        s.path[..path.len()].copy_from_slice(path.as_bytes());
        s.path_len = path.len();
        s.data[..data.len()].copy_from_slice(data);
        s.len = data.len();
        Ok(())
    }

    /// Number of files in the store.
    pub fn file_count(&self) -> usize {
        self.slots.iter().filter(|s| s.path_len != 0).count()
    }
}

impl<const FILES: usize, const CAP: usize> Storage for RamStorage<FILES, CAP> {
    fn unmountable(&self) -> bool {
        self.unmountable
    }

    fn discards_writes(&self) -> bool {
        self.unmountable || self.discard_writes
    }

    async fn list_files(
        &mut self,
        dir: &str,
        visit: &mut dyn FnMut(&str),
    ) -> Result<(), StoreError> {
        if self.fail_reads || self.discards_writes() {
            return Err(StoreError::Io);
        }
        for s in self.slots.iter().filter(|s| s.path_len != 0) {
            let path = s.path.get(..s.path_len).unwrap_or_default();
            if let Some(name) = core::str::from_utf8(path)
                .ok()
                .and_then(|p| p.strip_prefix(dir)?.strip_prefix('/'))
                .filter(|n| !n.contains('/'))
            {
                visit(name);
            }
        }
        Ok(())
    }

    async fn read(&mut self, path: &str, offset: u32, buf: &mut [u8]) -> Result<usize, StoreError> {
        if self.fail_reads {
            return Err(StoreError::Io);
        }
        if self.fail_next_reads > 0 {
            self.fail_next_reads -= 1;
            return Err(StoreError::Io);
        }
        let idx = self.find(path).ok_or(StoreError::NotFound)?;
        let s = &self.slots[idx];
        let start = usize::try_from(offset).map_or(s.len, |o| o.min(s.len));
        let n = (s.len - start).min(buf.len());
        buf[..n].copy_from_slice(&s.data[start..start + n]);
        Ok(n)
    }

    async fn len(&mut self, path: &str) -> Result<u32, StoreError> {
        if self.fail_len_once == Some(path) {
            self.fail_len_once = None;
            return Err(StoreError::Io);
        }
        if self.fail_len == Some(path) {
            return Err(StoreError::Io);
        }
        let idx = self.find(path).ok_or(StoreError::NotFound)?;
        u32::try_from(self.slots[idx].len).map_err(|_| StoreError::Io)
    }

    async fn write_atomic<S: WriteSource>(
        &mut self,
        path: &str,
        src: &mut S,
    ) -> Result<(), StoreError> {
        let late = self.late_error_at_op == Some(self.ops);
        if self.cut() {
            return Err(StoreError::Io);
        }
        if self.fail_writes > 0 {
            self.fail_writes -= 1;
            return Err(StoreError::Io);
        }
        if self.fail_path == Some(path) {
            return Err(StoreError::Io);
        }
        if self.discard_writes {
            return Ok(());
        }
        if path.is_empty() || path.len() > RAM_PATH_MAX {
            return Err(StoreError::NoSpace);
        }
        let mut len = 0;
        loop {
            if len == CAP {
                // Full: any further byte from the source does not fit.
                let mut probe = [0u8; 1];
                if src.next_chunk(&mut probe) != 0 {
                    return Err(StoreError::NoSpace);
                }
                break;
            }
            let n = src.next_chunk(&mut self.staging[len..]);
            if n == 0 {
                break;
            }
            len += n.min(CAP - len);
        }
        if blocks(len) > self.free() {
            return Err(StoreError::NoSpace);
        }
        let idx = match self.find(path) {
            Some(i) => i,
            None => self
                .slots
                .iter()
                .position(|s| s.path_len == 0)
                .ok_or(StoreError::NoSpace)?,
        };
        let s = &mut self.slots[idx];
        s.path[..path.len()].copy_from_slice(path.as_bytes());
        s.path_len = path.len();
        s.data[..len].copy_from_slice(&self.staging[..len]);
        s.len = len;
        self.staging[..len].zeroize();
        self.writes += 1;
        if late { Err(StoreError::Io) } else { Ok(()) }
    }

    async fn write_in_place<S: WriteSource>(
        &mut self,
        path: &str,
        src: &mut S,
    ) -> Result<(), StoreError> {
        if self.cut() {
            return Err(StoreError::Io);
        }
        if self.fail_writes > 0 {
            self.fail_writes -= 1;
            return Err(StoreError::Io);
        }
        if path.is_empty() || path.len() > RAM_PATH_MAX {
            return Err(StoreError::NoSpace);
        }
        let idx = match self.find(path) {
            Some(i) => i,
            None => self
                .slots
                .iter()
                .position(|s| s.path_len == 0)
                .ok_or(StoreError::NoSpace)?,
        };
        let fail_after = self.fail_in_place_after.take();
        let cap = match self.free() {
            0 => INLINE_MAX.min(CAP),
            n => n.saturating_mul(DEFAULT_BLOCK_SIZE as usize).min(CAP),
        };
        let s = &mut self.slots[idx];
        s.path[..path.len()].copy_from_slice(path.as_bytes());
        s.path_len = path.len();
        let mut pos = 0;
        loop {
            let limit = fail_after.map_or(cap, |f| f.min(cap));
            if pos >= limit {
                // Either the injected fault or a full file with data still pending.
                let mut probe = [0u8; 1];
                if src.next_chunk(&mut probe) == 0 && fail_after.is_none_or(|f| f > pos) {
                    break;
                }
                s.len = s.len.max(pos);
                return Err(if fail_after.is_some_and(|f| f <= pos) {
                    StoreError::Io
                } else {
                    StoreError::NoSpace
                });
            }
            let n = src.next_chunk(&mut s.data[pos..limit]);
            if n == 0 {
                break;
            }
            pos += n.min(limit - pos);
        }
        s.len = pos;
        self.writes += 1;
        Ok(())
    }

    async fn write_at(&mut self, path: &str, offset: u32, data: &[u8]) -> Result<(), StoreError> {
        if self.cut() {
            return Err(StoreError::Io);
        }
        if self.fail_writes > 0 {
            self.fail_writes -= 1;
            return Err(StoreError::Io);
        }
        let idx = self.find(path).ok_or(StoreError::NotFound)?;
        let free = self.free();
        let s = &mut self.slots[idx];
        let start = usize::try_from(offset).map_err(|_| StoreError::NoSpace)?;
        let end = start.checked_add(data.len()).ok_or(StoreError::NoSpace)?;
        if end > CAP || blocks(end).saturating_sub(blocks(s.len)) > free {
            return Err(StoreError::NoSpace);
        }
        if start > s.len {
            // A seek past the end leaves a hole that reads as zeros.
            s.data[s.len..start].fill(0);
        }
        s.data[start..end].copy_from_slice(data);
        s.len = s.len.max(end);
        self.writes += 1;
        Ok(())
    }

    /// All pieces or none (one failure injection, one count in `writes`), like a backend that
    /// writes a new copy and swaps it in.
    async fn patch_file(&mut self, path: &str, patches: &[Patch<'_>]) -> Result<(), StoreError> {
        if self.cut() {
            return Err(StoreError::Io);
        }
        if self.fail_writes > 0 {
            self.fail_writes -= 1;
            return Err(StoreError::Io);
        }
        let idx = self.find(path).ok_or(StoreError::NotFound)?;
        let s = &mut self.slots[idx];
        for p in patches {
            let stop = (p.offset as usize).checked_add(p.data.len());
            if stop.is_none_or(|e| e > s.len) {
                return Err(StoreError::NoSpace);
            }
        }
        for p in patches {
            let start = p.offset as usize; // checked above
            s.data[start..start + p.data.len()].copy_from_slice(p.data);
        }
        self.writes += 1;
        Ok(())
    }

    fn atomic_replace_preferred(&self, path: &str) -> bool {
        self.atomic_preferred
            .is_some_and(|only| only == path || only.is_empty())
    }

    async fn usage(&mut self) -> Result<StorageUsage, StoreError> {
        let used: usize = self.slots.iter().map(|s| s.len).sum();
        let kb = |n: usize| u32::try_from(n.div_ceil(1024)).unwrap_or(u32::MAX);
        Ok(StorageUsage {
            used_kb: kb(used),
            total_kb: kb(FILES.saturating_mul(CAP)),
        })
    }

    /// Counts in [`Self::writes`] and honours [`Self::fail_writes`] like a write.
    async fn truncate(&mut self, path: &str, len: u32) -> Result<(), StoreError> {
        if self.cut() {
            return Err(StoreError::Io);
        }
        if self.fail_writes > 0 {
            self.fail_writes -= 1;
            return Err(StoreError::Io);
        }
        let idx = self.find(path).ok_or(StoreError::NotFound)?;
        let s = &mut self.slots[idx];
        let len = usize::try_from(len).map_err(|_| StoreError::Io)?;
        if len > s.len {
            return Err(StoreError::Io);
        }
        // Wipe the dropped tail: records can carry secrets.
        s.data[len..s.len].zeroize();
        s.len = len;
        self.writes += 1;
        Ok(())
    }

    /// Not subject to [`Self::fail_writes`]; the power-cut model applies.
    async fn remove(&mut self, path: &str) -> Result<(), StoreError> {
        let late = self.late_error_at_op == Some(self.ops);
        if self.cut() {
            return Err(StoreError::Io);
        }
        if self.discard_writes {
            return Ok(());
        }
        let idx = self.find(path).ok_or(StoreError::NotFound)?;
        self.slots[idx] = Slot::EMPTY;
        if late { Err(StoreError::Io) } else { Ok(()) }
    }

    async fn free_blocks(&mut self, _path: &str) -> Result<Option<FreeBlocks>, StoreError> {
        let Some(total) = self.volume_blocks else {
            return Ok(None);
        };
        Ok(Some(FreeBlocks {
            free: u32::try_from(self.free()).unwrap_or(total),
            block_size: DEFAULT_BLOCK_SIZE,
        }))
    }

    fn total_blocks(&self, _path: &str) -> Option<u32> {
        self.volume_blocks
    }

    async fn format(&mut self) -> Result<(), StoreError> {
        for s in &mut self.slots {
            *s = Slot::EMPTY;
        }
        self.formats += 1;
        Ok(())
    }
}

/// Runs a future that never returns `Pending` (every [`RamStorage`] call) to completion.
///
/// # Panics
///
/// If the future is pending, which means it waits on something other than `RamStorage`.
pub fn block_on<F: Future>(fut: F) -> F::Output {
    let mut fut = pin!(fut);
    let mut cx = Context::from_waker(Waker::noop());
    match fut.as_mut().poll(&mut cx) {
        Poll::Ready(v) => v,
        Poll::Pending => panic!("block_on: future is pending; it does not run on RamStorage alone"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::SliceSource;

    type Ram = RamStorage<3, 64>;

    #[test]
    fn write_read_len_remove() {
        let mut s = Ram::new();
        block_on(s.write_atomic("/a", &mut SliceSource::new(b"hello"))).unwrap();
        assert_eq!(block_on(s.len("/a")), Ok(5));
        let mut b = [0u8; 8];
        assert_eq!(block_on(s.read("/a", 1, &mut b)), Ok(4));
        assert_eq!(&b[..4], b"ello");
        assert_eq!(block_on(s.read("/a", 5, &mut b)), Ok(0));
        assert_eq!(block_on(s.read("/a", u32::MAX, &mut b)), Ok(0));
        block_on(s.remove("/a")).unwrap();
        assert_eq!(block_on(s.len("/a")), Err(StoreError::NotFound));
        assert_eq!(block_on(s.remove("/a")), Err(StoreError::NotFound));
        assert_eq!(block_on(s.read("/a", 0, &mut b)), Err(StoreError::NotFound));
    }

    #[test]
    fn failed_write_keeps_old_file() {
        let mut s = Ram::new();
        s.put("/a", b"old").unwrap();
        s.fail_writes = 1;
        assert_eq!(
            block_on(s.write_atomic("/a", &mut SliceSource::new(b"new"))),
            Err(StoreError::Io)
        );
        assert_eq!(s.get("/a"), Some(&b"old"[..]));
        let big = [1u8; 65];
        assert_eq!(
            block_on(s.write_atomic("/a", &mut SliceSource::new(&big))),
            Err(StoreError::NoSpace)
        );
        assert_eq!(s.get("/a"), Some(&b"old"[..]));
    }

    #[test]
    fn capacity_edges() {
        let mut s = Ram::new();
        let full = [7u8; 64];
        block_on(s.write_atomic("/f", &mut SliceSource::new(&full))).unwrap();
        block_on(s.write_atomic("/e", &mut SliceSource::new(&[]))).unwrap();
        assert_eq!(s.get("/e"), Some(&[][..]));
        block_on(s.write_atomic("/g", &mut SliceSource::new(b"x"))).unwrap();
        assert_eq!(
            block_on(s.write_atomic("/h", &mut SliceSource::new(b"x"))),
            Err(StoreError::NoSpace)
        );
        let long = "/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        assert_eq!(
            block_on(s.write_atomic(long, &mut SliceSource::new(b"x"))),
            Err(StoreError::NoSpace)
        );
        block_on(s.format()).unwrap();
        assert_eq!(s.file_count(), 0);
    }

    #[test]
    fn write_at_overwrites_extends_and_never_creates() {
        let mut s = Ram::new();
        assert_eq!(
            block_on(s.write_at("/a", 0, b"x")),
            Err(StoreError::NotFound)
        );
        s.put("/a", b"abcdef").unwrap();
        block_on(s.write_at("/a", 2, b"XY")).unwrap();
        assert_eq!(s.get("/a"), Some(&b"abXYef"[..]), "no truncation");
        block_on(s.write_at("/a", 5, b"123")).unwrap();
        assert_eq!(s.get("/a"), Some(&b"abXYe123"[..]), "extends");
        block_on(s.write_at("/a", 10, b"Z")).unwrap();
        assert_eq!(
            s.get("/a"),
            Some(&b"abXYe123\0\0Z"[..]),
            "a gap reads as zeros"
        );
        block_on(s.write_at("/a", 3, &[])).unwrap();
        assert_eq!(s.get("/a").map(<[u8]>::len), Some(11));
        // Capacity: the last byte fits, one more does not, and nothing changes on failure.
        block_on(s.write_at("/a", 63, b"!")).unwrap();
        assert_eq!(
            block_on(s.write_at("/a", 64, b"!")),
            Err(StoreError::NoSpace)
        );
        assert_eq!(
            block_on(s.write_at("/a", u32::MAX, b"!!")),
            Err(StoreError::NoSpace)
        );
        assert_eq!(s.get("/a").map(<[u8]>::len), Some(64));
        s.fail_writes = 1;
        assert_eq!(block_on(s.write_at("/a", 0, b"q")), Err(StoreError::Io));
        assert_eq!(s.get("/a").map(|d| d[0]), Some(b'a'));
    }

    #[test]
    fn truncate_shrinks_refuses_growth_and_honours_faults() {
        let mut s = Ram::new();
        assert_eq!(block_on(s.truncate("/a", 0)), Err(StoreError::NotFound));
        s.put("/a", b"abcdef").unwrap();
        block_on(s.truncate("/a", 6)).unwrap();
        assert_eq!(s.get("/a"), Some(&b"abcdef"[..]), "same length: unchanged");
        block_on(s.truncate("/a", 2)).unwrap();
        assert_eq!(s.get("/a"), Some(&b"ab"[..]));
        assert_eq!(block_on(s.truncate("/a", 3)), Err(StoreError::Io));
        assert_eq!(s.get("/a"), Some(&b"ab"[..]), "growth refused");
        // The dropped tail does not come back through a later extension.
        block_on(s.write_at("/a", 4, b"z")).unwrap();
        assert_eq!(s.get("/a"), Some(&b"ab\0\0z"[..]));
        s.fail_writes = 1;
        assert_eq!(block_on(s.truncate("/a", 0)), Err(StoreError::Io));
        assert_eq!(s.get("/a").map(<[u8]>::len), Some(5));
        block_on(s.truncate("/a", 0)).unwrap();
        assert_eq!(s.get("/a"), Some(&[][..]));
    }

    #[test]
    fn power_cut_refuses_every_mutation_from_the_chosen_op_on() {
        let mut s = Ram::new();
        s.put("/a", b"abc").unwrap();
        s.cut_at_op = Some(1);
        block_on(s.write_at("/a", 0, b"X")).unwrap();
        assert_eq!(s.ops, 1);
        assert_eq!(block_on(s.write_at("/a", 0, b"Y")), Err(StoreError::Io));
        assert_eq!(
            block_on(s.write_atomic("/b", &mut SliceSource::new(b"b"))),
            Err(StoreError::Io)
        );
        assert_eq!(
            block_on(s.write_in_place("/a", &mut SliceSource::new(b"b"))),
            Err(StoreError::Io)
        );
        assert_eq!(block_on(s.patch_file("/a", &[])), Err(StoreError::Io));
        assert_eq!(block_on(s.truncate("/a", 0)), Err(StoreError::Io));
        assert_eq!(block_on(s.remove("/a")), Err(StoreError::Io));
        assert_eq!(s.ops, 7);
        assert_eq!(s.get("/a"), Some(&b"Xbc"[..]));
        assert_eq!(s.get("/b"), None);
        // Reads still work, and clearing the cut restores writes.
        assert_eq!(block_on(s.len("/a")), Ok(3));
        s.cut_at_op = None;
        block_on(s.remove("/a")).unwrap();
    }

    #[test]
    fn single_late_and_discarded_faults_and_free_blocks() {
        let mut s = RamStorage::<3, 8192>::new();
        s.fail_at_op = Some(0);
        s.late_error_at_op = Some(2);
        let w = |s: &mut RamStorage<3, 8192>, d: &[u8]| {
            block_on(s.write_atomic("/a", &mut SliceSource::new(d)))
        };
        assert_eq!(w(&mut s, b"1"), Err(StoreError::Io));
        assert_eq!(s.get("/a"), None);
        assert_eq!(w(&mut s, b"2"), Ok(()));
        assert_eq!(w(&mut s, b"3"), Err(StoreError::Io));
        assert_eq!(s.get("/a"), Some(&b"3"[..]), "written although it failed");
        s.discard_writes = true;
        assert_eq!(w(&mut s, b"4"), Ok(()));
        assert_eq!(block_on(s.remove("/a")), Ok(()));
        assert_eq!(s.get("/a"), Some(&b"3"[..]));
        s.fail_next_reads = 1;
        let mut b = [0u8; 1];
        assert_eq!(block_on(s.read("/a", 0, &mut b)), Err(StoreError::Io));
        assert_eq!(block_on(s.read("/a", 0, &mut b)), Ok(1));

        assert_eq!(block_on(s.free_blocks("/a")), Ok(None));
        s.volume_blocks = Some(10);
        s.put("/b", &[0; 4097]).unwrap();
        let free = block_on(s.free_blocks("/a")).unwrap().unwrap();
        assert_eq!(
            (free.free, free.block_size),
            (8, 4096),
            "one byte is inline"
        );
    }

    #[test]
    fn a_volume_with_blocks_limits_writes() {
        let mut s = RamStorage::<4, 8192>::new();
        s.volume_blocks = Some(3);
        let w = |s: &mut RamStorage<4, 8192>, p: &str, n: usize| {
            block_on(s.write_atomic(p, &mut SliceSource::new(&[1; 8192][..n])))
        };
        w(&mut s, "/a", 8192).unwrap();
        assert_eq!(
            w(&mut s, "/a", 4097),
            Err(StoreError::NoSpace),
            "two copies"
        );
        assert_eq!(s.get("/a").map(<[u8]>::len), Some(8192));
        w(&mut s, "/b", 100).unwrap();
        assert_eq!(w(&mut s, "/b", 65), Err(StoreError::NoSpace));
        w(&mut s, "/c", 64).unwrap();
        w(&mut s, "/c", 64).unwrap();
        assert_eq!(
            block_on(s.write_at("/c", 64, b"x")),
            Err(StoreError::NoSpace)
        );
        block_on(s.write_at("/b", 4000, b"x")).unwrap();
        let mut src = SliceSource::new(&[2; 65]);
        assert_eq!(
            block_on(s.write_in_place("/d", &mut src)),
            Err(StoreError::NoSpace)
        );
    }

    #[test]
    fn listing_gives_the_files_directly_in_a_directory() {
        let mut s = RamStorage::<6, 8>::new();
        for p in ["/x/a", "/x/b.tmp", "/xy", "/x/c/d", "/a"] {
            s.put(p, b"").unwrap();
        }
        let mut got = std::vec::Vec::new();
        block_on(s.list_files("/x", &mut |n| got.push(std::string::String::from(n)))).unwrap();
        assert_eq!(got, ["a", "b.tmp"]);
        got.clear();
        block_on(s.list_files("/none", &mut |n| got.push(n.into()))).unwrap();
        assert!(got.is_empty());
        s.discard_writes = true;
        assert_eq!(
            block_on(s.list_files("/x", &mut |_| ())),
            Err(StoreError::Io)
        );
    }

    #[test]
    fn usage_counts_used_and_total_kib_rounding_up() {
        let mut s = RamStorage::<2, 4096>::new();
        assert_eq!(
            block_on(s.usage()),
            Ok(StorageUsage {
                used_kb: 0,
                total_kb: 8
            })
        );
        s.put("/a", &[1; 1]).unwrap();
        s.put("/b", &[1; 2048]).unwrap();
        assert_eq!(block_on(s.usage()).map(|u| u.used_kb), Ok(3));
    }

    #[test]
    fn atomic_preference_is_off_unless_set() {
        let mut s = Ram::new();
        assert!(!s.atomic_replace_preferred("/contacts3"));
        s.atomic_preferred = Some("/contacts3");
        assert!(s.atomic_replace_preferred("/contacts3"));
        assert!(!s.atomic_replace_preferred("/channels2"));
        s.atomic_preferred = Some("");
        assert!(s.atomic_replace_preferred("/channels2"));
    }
}
