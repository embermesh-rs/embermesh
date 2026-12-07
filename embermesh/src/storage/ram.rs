//! In-memory [`Storage`] for host tests and `em-host`: fixed capacity, no heap.

use core::future::Future;
use core::pin::pin;
use core::task::{Context, Poll, Waker};

use zeroize::Zeroize;

use super::{Patch, Storage, StorageUsage, StoreError, WriteSource};

/// Longest path a [`RamStorage`] file can have.
pub const RAM_PATH_MAX: usize = 40;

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
    /// Fail every [`Storage::read`] with [`StoreError::Io`] while set.
    pub fail_reads: bool,
    /// Make the next [`Storage::write_in_place`] fail with [`StoreError::Io`] after this many
    /// bytes were written (leaves the new prefix over the old tail, like a power cut).
    pub fail_in_place_after: Option<usize>,
    /// Number of completed [`Storage::write_atomic`] and [`Storage::write_in_place`] calls.
    pub writes: u32,
    /// Number of times [`Storage::format`] ran.
    pub formats: u32,
    /// Path for which [`Storage::atomic_replace_preferred`] answers true (empty: every path).
    /// `None` (the default) models a volume that cannot hold two copies.
    pub atomic_preferred: Option<&'static str>,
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
            fail_reads: false,
            fail_in_place_after: None,
            writes: 0,
            formats: 0,
            atomic_preferred: None,
        }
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
    async fn read(&mut self, path: &str, offset: u32, buf: &mut [u8]) -> Result<usize, StoreError> {
        if self.fail_reads {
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
        let idx = self.find(path).ok_or(StoreError::NotFound)?;
        u32::try_from(self.slots[idx].len).map_err(|_| StoreError::Io)
    }

    async fn write_atomic<S: WriteSource>(
        &mut self,
        path: &str,
        src: &mut S,
    ) -> Result<(), StoreError> {
        if self.fail_writes > 0 {
            self.fail_writes -= 1;
            return Err(StoreError::Io);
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
        Ok(())
    }

    async fn write_in_place<S: WriteSource>(
        &mut self,
        path: &str,
        src: &mut S,
    ) -> Result<(), StoreError> {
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
        let s = &mut self.slots[idx];
        s.path[..path.len()].copy_from_slice(path.as_bytes());
        s.path_len = path.len();
        let mut pos = 0;
        loop {
            let limit = fail_after.map_or(CAP, |f| f.min(CAP));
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
        if self.fail_writes > 0 {
            self.fail_writes -= 1;
            return Err(StoreError::Io);
        }
        let idx = self.find(path).ok_or(StoreError::NotFound)?;
        let s = &mut self.slots[idx];
        let start = usize::try_from(offset).map_err(|_| StoreError::NoSpace)?;
        let end = start.checked_add(data.len()).ok_or(StoreError::NoSpace)?;
        if end > CAP {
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

    async fn remove(&mut self, path: &str) -> Result<(), StoreError> {
        let idx = self.find(path).ok_or(StoreError::NotFound)?;
        self.slots[idx] = Slot::EMPTY;
        Ok(())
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
